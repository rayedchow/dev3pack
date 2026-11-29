//! "Add attestation" for a finished devnet training run (`lib/server/run-attestations.ts`).
//!
//! 1. A browser wallet signs a challenge naming the run, its payment channel,
//!    the Gym, the score and a nonce. The server checks the ed25519 signature.
//! 2. The verified sealed grader writes a `record_result` account onchain. The
//!    program accepts it only from a grader with a live record for approved code.
//!
//! What the score is: the sealed grader's mean reward on the run's first graded
//! group (before) and its last graded group (after). It is a training reward,
//! not a held-out test, and the record says so with `heldout_n = 0` (held-out
//! sealed tests always record n > 0). A held-out test needs the trained model
//! itself, which runs on the trainer's GPUs, so it is not offered here.
//!
//! How the wallet relates to the run (shown as is, never upgraded):
//! - "channel-trainer": the wallet that opened the run's payment channel.
//! - "linked": the browser wallet linked (`wallet_links`) to the trainer
//!   handle that owns the run's model.
//! - "unlinked": any other wallet. Allowed only while the owning trainer has no
//!   linked wallet; then it is recorded as the attesting wallet and labelled so.
//!
//! Fields in the record: run_id = sha256(run id | channel)[0..16], so there is
//! one attestation per run (the PDA is per Gym + run_id). model_before =
//! sha256(channel), model_after = sha256(wallet | wallet signature), which binds
//! the wallet's signature to the onchain record. The wallet, message and
//! signature are kept in `.modelmon/attestations.json` so the UI can show them
//! and anyone can recompute the hash.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anchor_client::solana_sdk::pubkey::Pubkey;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::enclave::grader::{enclave, RecordResultInput, ResultKind};
use crate::external_runs::read_tabs;
use crate::files::{read_json, state_path, write_json};
use crate::http::{ApiError, ApiResult};
use crate::js::{self, now_ms};
use crate::monitor::{demo_runs, is_active_run, MonitorRun};
use crate::solana::{all, fetch, gym_pda, hex, result_pda};
use crate::verification::{cached, grader_view, gym_chain_view, uncache};
use crate::wallet_links::{read_links, verify};

/// "channel-trainer" | "linked" | "unlinked".
pub type WalletRole = String;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunAttestation {
    pub run_id: String,
    pub gym_id: String,
    pub channel: String,
    pub record_run_id: String,
    pub result: String,
    pub tx: String,
    pub wallet: String,
    pub wallet_role: WalletRole,
    pub trainer: String,
    pub message: String,
    pub signature: String,
    pub wallet_hash: String,
    pub before: f64,
    pub after: f64,
    #[serde(serialize_with = "crate::js::ser_num")]
    pub reps: f64,
    pub recorded_at: String,
}

type Index = BTreeMap<String, RunAttestation>;

const CHALLENGE_TTL_MS: i64 = 5 * 60_000;

fn index_file() -> std::path::PathBuf {
    state_path(&["attestations.json"])
}

fn read_index() -> Index {
    read_json(&index_file(), Index::new())
}

/// Pending challenges by `run|wallet`.
fn challenges() -> std::sync::MutexGuard<'static, HashMap<String, (String, i64)>> {
    static PENDING: OnceLock<Mutex<HashMap<String, (String, i64)>>> = OnceLock::new();
    PENDING.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// One attestation at a time per run.
fn run_lock(run_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    locks.entry(run_id.to_string()).or_default().clone()
}

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn find_run(id: &str) -> ApiResult<MonitorRun> {
    demo_runs()?.into_iter().find(|r| r.id == id).ok_or_else(|| ApiError::not_found("Run not found."))
}

#[derive(Debug, Clone, Serialize)]
pub struct Score {
    pub before: f64,
    pub after: f64,
    pub groups: usize,
}

fn score(run: &MonitorRun) -> Option<Score> {
    let points: Vec<_> = run.score_history.as_ref().unwrap_or(&run.history).iter().filter(|p| p.reps > 0.0).collect();
    Some(Score { before: points.first()?.reward, after: points.last()?.reward, groups: points.len() })
}

fn linked_wallet_for(trainer: &str) -> Option<String> {
    read_links().into_iter().find(|(_, l)| l.trainer == trainer).map(|(address, _)| address)
}

fn record_run_id(run: &MonitorRun) -> [u8; 16] {
    let digest = sha256(&[
        b"modelmon:training-attestation:v1|",
        run.id.as_bytes(),
        b"|",
        run.channel.as_deref().unwrap_or("").as_bytes(),
    ]);
    digest[..16].try_into().unwrap()
}

fn wallet_hash(wallet: &str, signature: &[u8]) -> String {
    hex(&sha256(&[b"modelmon:attest-wallet:v1|", wallet.as_bytes(), b"|", signature]))
}

pub fn existing_attestation(run_id: &str) -> Option<RunAttestation> {
    read_index().remove(run_id)
}

struct Status {
    eligible: bool,
    reason: Option<&'static str>,
    attestation: Option<RunAttestation>,
    score: Option<(Score, f64)>,
    trainer: String,
}

fn status_of(run: &MonitorRun) -> Status {
    let existing = existing_attestation(&run.id);
    let s = score(run);
    let reason = if run.channel.is_none() || run.source != "Devnet" {
        Some("Only devnet runs graded by the sealed grader can be attested.")
    } else if is_active_run(&run.status) {
        Some("The run is still training. Attest it once it finishes.")
    } else if s.is_none() {
        Some("The run has no graded groups.")
    } else {
        None
    };
    Status {
        eligible: reason.is_none() && existing.is_none(),
        reason,
        attestation: existing,
        score: s.map(|s| (s, run.reps)),
        trainer: run.model.trainer.clone(),
    }
}

/// What the run would attest, and whether it can yet.
pub fn attestation_status(run_id: &str) -> ApiResult<Value> {
    let run = find_run(run_id)?;
    let s = status_of(&run);
    Ok(json!({
        "eligible": s.eligible,
        "reason": s.reason,
        "attestation": s.attestation,
        "score": s.score.map(|(score, reps)| json!({ "before": score.before, "after": score.after, "groups": score.groups, "reps": js::number(reps) })),
        "trainer": s.trainer,
        "linkedWallet": linked_wallet_for(&run.model.trainer),
    }))
}

fn wallet_role(run: &MonitorRun, address: &str, channel_trainer: &str) -> ApiResult<WalletRole> {
    if address == channel_trainer {
        return Ok("channel-trainer".into());
    }
    match linked_wallet_for(&run.model.trainer) {
        Some(linked) if linked == address => Ok("linked".into()),
        Some(linked) => Err(ApiError::new(
            403,
            format!("Trainer “{}” owns this run and is linked to wallet {linked}. Sign with that wallet.", run.model.trainer),
        )),
        None => Ok("unlinked".into()),
    }
}

fn check_address(address: Option<&Value>) -> ApiResult<String> {
    let Some(address) = address.and_then(Value::as_str) else {
        return Err(ApiError::bad_request("Send the wallet address."));
    };
    match bs58::decode(address).into_vec() {
        Ok(bytes) if bytes.len() == 32 => Ok(address.to_string()),
        _ => Err(ApiError::bad_request("That is not a valid Solana wallet address.")),
    }
}

/// Step 1: the message the wallet signs.
pub fn attestation_challenge(run_id: &str, address: Option<&Value>) -> ApiResult<Value> {
    let wallet = check_address(address)?;
    let run = find_run(run_id)?;
    let status = status_of(&run);
    if status.attestation.is_some() {
        return Err(ApiError::new(409, "This run is already attested."));
    }
    let (true, Some((s, reps))) = (status.eligible, status.score) else {
        return Err(ApiError::new(409, status.reason.unwrap_or("This run cannot be attested.")));
    };
    let message = [
        "Modélmon: attest this training run on Solana devnet.".to_string(),
        format!("Run: {}", run.id),
        format!("Channel: {}", run.channel.as_deref().unwrap_or("undefined")),
        format!("Gym: {}", run.gym_id),
        format!(
            "Score: training reward {:.4} → {:.4} (first → last graded group, {} rollouts), graded in the sealed grader. Not a held-out test.",
            s.before,
            s.after,
            js::num_str(reps)
        ),
        format!("Wallet: {wallet}"),
        format!("Nonce: {}", hex(&rand::random::<[u8; 16]>())),
        "Signing does not move funds.".to_string(),
    ]
    .join("\n");
    challenges().insert(format!("{}|{wallet}", run.id), (message.clone(), now_ms() + CHALLENGE_TTL_MS));
    Ok(json!({ "message": message }))
}

/// Step 2: check the wallet's signature, then have the verified grader write the record.
pub async fn attest_run(run_id: &str, input: &Value) -> ApiResult<Value> {
    let wallet = check_address(input.get("address"))?;
    if let Some(prior) = existing_attestation(run_id) {
        return Ok(json!({ "already": true, "attestation": prior }));
    }
    let lock = run_lock(run_id);
    let _guard = lock.lock().await;
    if let Some(done) = existing_attestation(run_id) {
        return Ok(json!({ "already": true, "attestation": done }));
    }

    let run = find_run(run_id)?;
    let key = format!("{}|{wallet}", run.id);
    let challenge = challenges().remove(&key);
    let Some((message, _)) = challenge.filter(|(_, expires)| *expires >= now_ms()) else {
        return Err(ApiError::new(409, "That request expired. Click Add attestation again."));
    };
    let sig = bs58::decode(input.get("signature").and_then(Value::as_str).unwrap_or(""))
        .into_vec()
        .map_err(|_| ApiError::bad_request("The signature could not be read."))?;
    let wallet_key: [u8; 32] = bs58::decode(&wallet).into_vec().ok().and_then(|b| b.try_into().ok()).unwrap_or([0; 32]);
    if sig.len() != 64 || !verify(&message, &sig, &wallet_key) {
        return Err(ApiError::new(401, "The signature does not match this wallet."));
    }

    let status = status_of(&run);
    let (true, Some((s, reps))) = (status.eligible, status.score) else {
        return Err(ApiError::new(409, status.reason.unwrap_or("This run cannot be attested.")));
    };
    let channel = run.channel.clone().unwrap_or_default();
    let channel_key: Option<Pubkey> = channel.parse().ok();
    let account = match channel_key {
        Some(k) => fetch::<modelmon::Channel>(&k).await.ok().flatten(),
        None => None,
    };
    let channel_trainer = account
        .map(|a| a.trainer.to_string())
        .or_else(|| read_tabs().get(&channel).map(|t| t.trainer.clone()))
        .unwrap_or_default();
    let role = wallet_role(&run, &wallet, &channel_trainer)?;

    let e = enclave().await?;
    let gym = gym_chain_view(&run.gym_id).await?;
    let Some(gym) = gym else { return Err(ApiError::new(409, "This Gym is not registered on devnet.")) };
    if gym.grader != anchor_client::solana_sdk::signer::Signer::pubkey(&e.id.sign).to_string() {
        return Err(ApiError::new(409, "The Gym's grader is not the one running here, so it cannot sign this record."));
    }
    let run_id_bytes = record_run_id(&run);
    let gym_key = gym_pda(&run.gym_id);
    let result_key = result_pda(&gym_key, &run_id_bytes);
    if fetch::<modelmon::ResultRecord>(&result_key).await?.is_some() {
        return Err(ApiError::new(409, format!("This run already has an onchain record ({result_key}).")));
    }

    let walleth = wallet_hash(&wallet, &sig);
    let rec = e
        .record_result(RecordResultInput {
            gym_id: run.gym_id.clone(),
            run_id: run_id_bytes,
            kind: ResultKind::Evolution,
            model_before: hex(&sha256(&[b"modelmon:training-run:v1|", channel.as_bytes()])),
            model_after: walleth.clone(),
            before: s.before * 100.0,
            after: s.after * 100.0,
            ci: 0.0,
            n: 0, // not a held-out test
            reps: reps as u64,
            cost: js::round(run.accepted.unwrap_or(0.0) * 1e6) as u64,
        })
        .await?;
    if !rec.ok {
        let tx = rec.tx.as_deref().map(|t| format!(" (tx {t})")).unwrap_or_default();
        return Err(ApiError::new(502, format!("The record was refused onchain: {}{tx}", rec.error.unwrap_or_default())));
    }

    let attestation = RunAttestation {
        run_id: run.id.clone(),
        gym_id: run.gym_id.clone(),
        channel,
        record_run_id: hex(&run_id_bytes),
        result: rec.result.unwrap_or_default(),
        tx: rec.tx.unwrap_or_default(),
        wallet,
        wallet_role: role,
        trainer: run.model.trainer.clone(),
        message,
        signature: bs58::encode(&sig).into_string(),
        wallet_hash: walleth,
        before: s.before,
        after: s.after,
        reps,
        recorded_at: js::iso(now_ms()),
    };
    let mut index = read_index();
    index.insert(run.id.clone(), attestation.clone());
    write_json(&index_file(), &index, 0o644)?;
    uncache(&results_key(&run.gym_id));
    Ok(json!({ "already": false, "attestation": attestation }))
}

/* ---------- Reading a Gym's records ---------- */

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultGrader {
    pub key: String,
    pub record: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResultWallet {
    pub address: String,
    pub role: WalletRole,
    pub trainer: String,
    pub signature: String,
    pub hash_matches: bool,
    pub tx: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GymResult {
    pub address: String,
    /// "training-reward" | "held-out" | "badge".
    pub kind: &'static str,
    pub before: f64,
    pub after: f64,
    pub ci: f64,
    pub heldout_n: u16,
    pub reps: u64,
    pub recorded_at: i64,
    pub grader: ResultGrader,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet: Option<ResultWallet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

fn results_key(gym_id: &str) -> String {
    format!("results:{gym_id}")
}

/// The Gym's onchain result records (badges, held-out tests, training-run attestations), newest first.
pub async fn gym_results(gym_id: &str) -> anyhow::Result<Vec<GymResult>> {
    cached(&results_key(gym_id), Duration::from_secs(15), async {
        let gym_key = gym_pda(gym_id);
        let rows = all::<modelmon::ResultRecord>(vec![(8, gym_key.to_bytes().to_vec())]).await?;
        let index: Vec<RunAttestation> = read_index().into_values().collect();
        let mut graders = HashMap::new();
        for (_, a) in &rows {
            let key = a.grader.to_string();
            if !graders.contains_key(&key) {
                let view = grader_view(&key).await?;
                graders.insert(key, view);
            }
        }
        let mut results: Vec<GymResult> = rows
            .iter()
            .map(|(address, a)| {
                let address = address.to_string();
                let local = index.iter().find(|x| x.result == address);
                let grader = &graders[&a.grader.to_string()];
                GymResult {
                    kind: if a.kind == 0 {
                        "badge"
                    } else if a.heldout_n > 0 {
                        "held-out"
                    } else {
                        "training-reward"
                    },
                    before: f64::from(a.before_bps) / 10000.0,
                    after: f64::from(a.after_bps) / 10000.0,
                    ci: f64::from(a.ci_bps) / 10000.0,
                    heldout_n: a.heldout_n,
                    reps: a.reps,
                    recorded_at: a.recorded_at,
                    grader: ResultGrader { key: grader.key.clone(), record: grader.record.clone(), hardware: grader.hardware },
                    run_id: local.map(|l| l.run_id.clone()),
                    wallet: local.map(|l| ResultWallet {
                        address: l.wallet.clone(),
                        role: l.wallet_role.clone(),
                        trainer: l.trainer.clone(),
                        signature: l.signature.clone(),
                        tx: l.tx.clone(),
                        hash_matches: bs58::decode(&l.signature)
                            .into_vec()
                            .is_ok_and(|sig| hex(&a.model_after) == wallet_hash(&l.wallet, &sig)),
                    }),
                    address,
                }
            })
            .collect();
        results.sort_by(|x, y| y.recorded_at.cmp(&x.recorded_at));
        Ok(results)
    })
    .await
}
