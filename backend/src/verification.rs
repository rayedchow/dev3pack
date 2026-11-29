//! Read-only views of the trust layer for the run monitor and Gym pages
//! (`lib/server/verification.ts`): the onchain grader records (the
//! SCC-shaped record Solana programs check), Gym registry entries, payment
//! channels, and what the sealed grader did with each rollout of a channel.
//!
//! Everything here is read from devnet accounts, the grader's tab on disk, or
//! the grader's own event feed. Nothing is invented. Nothing secret is
//! returned: no answers, hidden checks, keys, model outputs or the RPC URL.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anchor_client::solana_sdk::commitment_config::CommitmentConfig;
use anchor_client::solana_sdk::pubkey::Pubkey;
use serde::Serialize;
use serde_json::{json, Value};
use solana_client::rpc_client::GetConfirmedSignaturesForAddress2Config;

use crate::events::recent_events;
use crate::external_runs::{read_tabs, usd, Tab};
use crate::js::{self, now_ms, parse_iso};
use crate::solana::{config_pda, fetch, grader_pda, gym_pda, hex, maybe_deployment, program_id, rpc};

/* ---------- Small TTL cache (devnet reads are slow and rate limited) ---------- */

type Entry = (Instant, Arc<dyn Any + Send + Sync>);

fn cache() -> std::sync::MutexGuard<'static, HashMap<String, Entry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns the cached value for `key` if younger than `ttl`, otherwise loads it.
/// Failures are not cached.
pub(crate) async fn cached<T, F>(key: &str, ttl: Duration, load: F) -> anyhow::Result<T>
where
    T: Clone + Send + Sync + 'static,
    F: Future<Output = anyhow::Result<T>>,
{
    if let Some((at, value)) = cache().get(key) {
        if at.elapsed() < ttl {
            if let Some(v) = value.downcast_ref::<T>() {
                return Ok(v.clone());
            }
        }
    }
    let value = load.await?;
    cache().insert(key.to_string(), (Instant::now(), Arc::new(value.clone())));
    Ok(value)
}

/// Drops a cached value so the next read goes to devnet.
pub(crate) fn uncache(key: &str) {
    cache().remove(key);
}

/* ---------- Off-chain facts the onchain record cannot carry ---------- */

/// Gyms registered on devnet outside the local deployment file (the Phala TDX
/// grader's Gym). Only the id is listed here; every value shown is read onchain.
const EXTRA_GYMS: &[&str] = &["solana-transactions-tdx"];

#[derive(Debug, Clone, Serialize)]
pub struct OffchainCheck {
    pub by: &'static str,
    pub checksum: &'static str,
    pub url: &'static str,
}

/// The attestation authority's off-chain check of a hardware report, where one
/// was published. The onchain record carries hardware, code hash, slot and
/// expiry, not the quote verification itself.
fn offchain_check(key: &str) -> Option<OffchainCheck> {
    (key == "ESnVHdtwfohnU4Cx6J4R3FutddQFFWSTSQfHqgpHGcz").then_some(OffchainCheck {
        by: "Phala DCAP verification service",
        checksum: "687a91da8dbf23791b24d7a3877d6e669a724dafafd2de12983ec96835d05dfc",
        url: "https://proof.t16z.com/reports/687a91da8dbf23791b24d7a3877d6e669a724dafafd2de12983ec96835d05dfc",
    })
}

const HARDWARE: [&str; 3] = ["none", "tdx", "sev-snp"];

fn now_secs() -> f64 {
    now_ms() as f64 / 1000.0
}

/* ---------- Program config ---------- */

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigView {
    pub address: String,
    pub attestation_authority: String,
    pub allow_unattested: bool,
    pub timelock_secs: i64,
    pub approved: Vec<String>,
    pub mint: String,
    pub treasury: String,
}

pub async fn config_view() -> anyhow::Result<ConfigView> {
    cached("config", Duration::from_secs(15), async {
        let c = fetch::<modelmon::Config>(&config_pda())
            .await?
            .ok_or_else(|| anyhow::anyhow!("Account does not exist or has no data {}", config_pda()))?;
        Ok(ConfigView {
            address: config_pda().to_string(),
            attestation_authority: c.attestation_authority.to_string(),
            allow_unattested: c.allow_unattested,
            timelock_secs: c.timelock_secs,
            approved: c.approved.iter().map(|h| hex(h)).collect(),
            mint: c.mint.to_string(),
            treasury: c.treasury.to_string(),
        })
    })
    .await
}

/* ---------- Grader records ---------- */

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraderView {
    pub key: String,
    pub record: String,
    pub exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<&'static str>,
    /// Who wrote the record: an attestation authority today; "scc" once SCC's program is public.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_slot: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// Not expired, at the time of the read.
    pub live: bool,
    /// The record's code hash is on the program's approved list.
    pub approved: bool,
    /// The program accepts hardware = none only while the devnet config allows it.
    pub accepted_because_devnet: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offchain_check: Option<OffchainCheck>,
}

pub async fn grader_view(key: &str) -> anyhow::Result<GraderView> {
    cached(&format!("grader:{key}"), Duration::from_secs(10), async {
        let grader: Pubkey = key.parse().map_err(|_| anyhow::anyhow!("Invalid public key input"))?;
        let record = grader_pda(&grader);
        let (rec, config) = tokio::join!(fetch::<modelmon::GraderRecord>(&record), config_view());
        let (rec, config) = (rec?, config?);
        let mut view = GraderView {
            key: key.to_string(),
            record: record.to_string(),
            exists: false,
            hardware: None,
            source: None,
            code_hash: None,
            report_slot: None,
            expires_at: None,
            live: false,
            approved: false,
            accepted_because_devnet: false,
            offchain_check: offchain_check(key),
        };
        let Some(rec) = rec else { return Ok(view) };
        let code_hash = hex(&rec.code_hash);
        let hardware = HARDWARE.get(rec.hardware as usize).copied().unwrap_or("none");
        view.exists = true;
        view.hardware = Some(hardware);
        view.source = Some(if rec.source == 1 { "scc" } else { "attestation-authority" });
        view.report_slot = Some(rec.report_slot);
        view.expires_at = Some(rec.expires_at);
        view.live = rec.expires_at as f64 > now_secs();
        view.approved = config.approved.contains(&code_hash);
        view.accepted_because_devnet = hardware == "none" && config.allow_unattested;
        view.code_hash = Some(code_hash);
        Ok(view)
    })
    .await
}

/* ---------- Gyms ---------- */

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GymSplit {
    pub leader_bps: u16,
    pub contributor_bps: u16,
    pub platform_bps: u16,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GymChainView {
    pub gym_id: String,
    pub address: String,
    pub grader: String,
    pub grader_version: String,
    pub price_per_rep: f64,
    pub split: GymSplit,
    pub train_tasks: u16,
    pub heldout_tasks: u16,
    pub exclusive_until: Option<i64>,
    pub leader: String,
}

pub async fn gym_chain_view(gym_id: &str) -> anyhow::Result<Option<GymChainView>> {
    cached(&format!("gym:{gym_id}"), Duration::from_secs(20), async {
        let Some(a) = fetch::<modelmon::Gym>(&gym_pda(gym_id)).await? else { return Ok(None) };
        Ok(Some(GymChainView {
            gym_id: a.gym_id.clone(),
            address: gym_pda(gym_id).to_string(),
            grader: a.grader.to_string(),
            grader_version: hex(&a.grader_version),
            price_per_rep: a.price_per_rep as f64 / 1e6,
            split: GymSplit { leader_bps: a.leader_bps, contributor_bps: a.contributor_bps, platform_bps: a.platform_bps },
            train_tasks: a.train_tasks,
            heldout_tasks: a.heldout_tasks,
            exclusive_until: (a.exclusive_until as f64 > now_secs()).then_some(a.exclusive_until),
            leader: a.leader.to_string(),
        }))
    })
    .await
}

/// A Gym's registry entry plus the onchain record of the grader that holds it.
pub async fn gym_verification(gym_id: &str) -> anyhow::Result<Option<Value>> {
    let Some(gym) = gym_chain_view(gym_id).await? else { return Ok(None) };
    let (grader, config) = tokio::join!(grader_view(&gym.grader), config_view());
    Ok(Some(json!({ "programId": program_id().to_string(), "gym": gym, "grader": grader?, "config": config? })))
}

/// Every grader on the program the app knows about, with the Gyms each one holds.
pub async fn trust_overview() -> anyhow::Result<Value> {
    cached("overview", Duration::from_secs(15), async {
        let mut ids: Vec<String> = maybe_deployment().map(|d| d.gyms.into_keys().collect()).unwrap_or_default();
        for extra in EXTRA_GYMS {
            if !ids.iter().any(|i| i == extra) {
                ids.push(extra.to_string());
            }
        }
        let views = futures::future::join_all(ids.iter().map(|id| gym_chain_view(id))).await;
        let gyms: Vec<GymChainView> = views.into_iter().filter_map(|v| v.ok().flatten()).collect();
        let mut keys: Vec<&str> = Vec::new();
        for g in &gyms {
            if !keys.contains(&g.grader.as_str()) {
                keys.push(&g.grader);
            }
        }
        let graders = futures::future::join_all(keys.iter().map(|k| grader_view(k))).await;
        let graders = graders
            .into_iter()
            .map(|v| {
                let v = v?;
                let held: Vec<Value> =
                    gyms.iter().filter(|x| x.grader == v.key).map(|x| json!({ "id": x.gym_id, "address": x.address })).collect();
                let mut out = serde_json::to_value(&v)?;
                out["gyms"] = Value::Array(held);
                Ok(out)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(json!({ "programId": program_id().to_string(), "config": config_view().await?, "graders": graders }))
    })
    .await
}

/* ---------- Channels and rollouts ---------- */

pub fn read_tab(channel: &str) -> Option<Tab> {
    read_tabs().get(channel).cloned()
}

#[derive(Debug, Clone)]
struct SignatureRow {
    signature: String,
    ok: bool,
    at: Option<i64>,
}

/// Transactions that touched the channel account: its opening deposit, the settlement, and any refused attempts.
async fn channel_history(channel: &Pubkey) -> anyhow::Result<Vec<SignatureRow>> {
    cached(&format!("history:{channel}"), Duration::from_secs(20), async {
        let config = GetConfirmedSignaturesForAddress2Config {
            limit: Some(40),
            commitment: Some(CommitmentConfig::confirmed()),
            ..Default::default()
        };
        let sigs = rpc().get_signatures_for_address_with_config(channel, config).await?;
        Ok(sigs
            .into_iter()
            .map(|s| SignatureRow { signature: s.signature, ok: s.err.is_none(), at: s.block_time.map(|t| t * 1000) })
            .collect())
    })
    .await
}

/// One rollout's sandbox as the monitor draws it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sandbox {
    /// Position in the channel's tab, counted from the first graded rollout. Stable, used in URLs.
    pub rep: u64,
    pub group: usize,
    /// The trainer's rollout id within its group, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// "grading" | "scored" | "flagged" | "error".
    pub status: &'static str,
    /// This rollout's own reward, from the grader's response.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward: Option<f64>,
    /// Mean of its group, when the per-rollout reward is no longer in the grader's recent feed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_mean: Option<f64>,
    pub at: i64,
}

#[derive(Debug, Clone)]
struct ScoredEvent {
    at: i64,
    group_id: Option<Value>,
    task_id: Option<Value>,
    reps: f64,
    /// `{id, status, reward}` per rollout.
    rewards: Vec<Value>,
}

struct Request {
    at: i64,
    group_id: Option<Value>,
    rollouts: u64,
}

struct Feed {
    scored: Vec<ScoredEvent>,
    in_flight: Vec<Request>,
    /// Grading latency by the group's end rep (`String(d.reps)`).
    timing: HashMap<String, i64>,
}

fn js_key(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => js::num_str(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "undefined".into(),
    }
}

fn feed_for(channel: &str) -> Feed {
    let mut scored = Vec::new();
    let mut requests: Vec<Request> = Vec::new();
    let mut timing = HashMap::new();
    for e in recent_events(0) {
        let Some(d) = e.data.as_ref().filter(|d| d.get("channel").and_then(Value::as_str) == Some(channel)) else {
            continue;
        };
        let at = parse_iso(&e.at).unwrap_or(0);
        let group_id = d.get("groupId").cloned();
        match e.kind.as_str() {
            "grade.request" => {
                let rollouts = js::to_number(d.get("rollouts"));
                requests.push(Request { at, group_id, rollouts: if rollouts.is_finite() && rollouts > 0.0 { rollouts as u64 } else { 0 } });
            }
            "grade.scored" => {
                if let Some(req) = requests.iter().rev().find(|r| r.group_id == group_id && r.at <= at) {
                    timing.insert(js_key(d.get("reps")), at - req.at);
                }
                scored.push(ScoredEvent {
                    at,
                    group_id,
                    task_id: d.get("taskId").cloned(),
                    reps: js::to_number(d.get("reps")),
                    rewards: d.get("rewards").and_then(Value::as_array).cloned().unwrap_or_default(),
                });
            }
            _ => {}
        }
    }
    // A request with no score after it is still inside the grader.
    let in_flight = requests.into_iter().filter(|r| !scored.iter().any(|s| s.at >= r.at && s.group_id == r.group_id)).collect();
    Feed { scored, in_flight, timing }
}

struct Group<'a> {
    index: usize,
    start: u64,
    end: u64,
    size: u64,
    mean: f64,
    at: i64,
    cumulative: f64,
    charged: f64,
    scored: Option<&'a ScoredEvent>,
    flags: Vec<&'a crate::external_runs::TabFlag>,
    latency_ms: Option<i64>,
}

fn sandboxes(grp: &Group) -> Vec<Sandbox> {
    if let Some(scored) = grp.scored.filter(|s| s.rewards.len() as u64 == grp.size) {
        return scored
            .rewards
            .iter()
            .enumerate()
            .map(|(i, r)| Sandbox {
                rep: grp.start + i as u64 + 1,
                group: grp.index,
                id: r.get("id").and_then(Value::as_str).map(String::from),
                status: match r.get("status").and_then(Value::as_str) {
                    Some("flagged") => "flagged",
                    Some("error") => "error",
                    _ => "scored",
                },
                reward: r.get("reward").and_then(Value::as_f64),
                group_mean: None,
                at: grp.at,
            })
            .collect();
    }
    // Older groups: the tab keeps the group mean and the flagged rollout ids, not each reward.
    (0..grp.size as usize)
        .map(|i| {
            let id = grp.flags.get(i).map(|f| f.rollout.clone());
            Sandbox {
                rep: grp.start + i as u64 + 1,
                group: grp.index,
                status: if id.is_some() { "flagged" } else { "scored" },
                group_mean: if id.is_some() { None } else { Some(grp.mean) },
                id,
                reward: None,
                at: grp.at,
            }
        })
        .collect()
}

/// What the sealed grader did on one payment channel. `None` when it has no tab for it.
/// `limit` and `rep` are the query values as JavaScript numbers (NaN when unparseable).
pub async fn channel_view(channel: &str, limit: f64, rep: Option<f64>) -> anyhow::Result<Option<Value>> {
    let Some(tab) = read_tab(channel) else { return Ok(None) };
    // Math.max(1, Math.min(60, limit)), where NaN stays NaN and limits nothing in.
    let limit = if limit.is_nan() { None } else { Some(limit.clamp(1.0, 60.0)) };
    let feed = feed_for(channel);
    let by_end = |reps: u64| feed.scored.iter().rev().find(|s| s.reps == reps as f64);

    let groups: Vec<Group> = tab
        .groups
        .iter()
        .enumerate()
        .map(|(i, grp)| {
            let prev = i.checked_sub(1).map(|p| &tab.groups[p]);
            let start = prev.map_or(0, |p| p.reps);
            let at = parse_iso(&grp.at).unwrap_or(0);
            let prev_at = prev.map_or(0, |p| parse_iso(&p.at).unwrap_or(0));
            Group {
                index: i + 1,
                start,
                end: grp.reps,
                size: grp.reps - start,
                mean: grp.mean,
                at,
                cumulative: usd(&grp.cumulative),
                charged: usd(&grp.cumulative) - usd(prev.map_or("0", |p| p.cumulative.as_str())),
                scored: by_end(grp.reps),
                flags: tab
                    .flags
                    .iter()
                    .filter(|f| parse_iso(&f.at).is_some_and(|t| t <= at && t > prev_at))
                    .collect(),
                latency_ms: feed.timing.get(&js::num_str(grp.reps as f64)).copied(),
            }
        })
        .collect();

    let mut recent: Vec<Sandbox> = Vec::new();
    let mut before = 0;
    for (k, r) in feed.in_flight.iter().enumerate() {
        for i in 0..r.rollouts {
            recent.push(Sandbox {
                rep: tab.reps + before + i + 1,
                group: groups.len() + k + 1,
                id: None,
                status: "grading",
                reward: None,
                group_mean: None,
                at: r.at,
            });
        }
        before += r.rollouts;
    }
    recent.reverse();
    if let Some(limit) = limit {
        for grp in groups.iter().rev() {
            if recent.len() as f64 >= limit {
                break;
            }
            recent.extend(sandboxes(grp).into_iter().rev());
        }
    }
    recent.truncate(limit.map_or(0, |l| l as usize));

    let mut focus = Value::Null;
    if let Some(rep) = rep {
        if let Some(grp) = groups.iter().find(|x| rep > x.start as f64 && rep <= x.end as f64) {
            if let Some(sandbox) = sandboxes(grp).into_iter().find(|b| b.rep as f64 == rep) {
                let flag = sandbox.id.as_ref().and_then(|id| grp.flags.iter().find(|f| f.rollout == *id));
                focus = json!({
                    "sandbox": sandbox,
                    "group": {
                        "index": grp.index,
                        "trainerGroupId": grp.scored.and_then(|s| s.group_id.clone()),
                        "size": grp.size,
                        "mean": grp.mean,
                        "at": grp.at,
                        "firstRep": grp.start + 1,
                        "lastRep": grp.end,
                        "latencyMs": grp.latency_ms,
                        "rewards": grp.scored.map(|s| s.rewards.iter().map(|r| json!({ "status": r.get("status"), "reward": r.get("reward") })).collect::<Vec<_>>()),
                    },
                    "taskId": grp.scored.and_then(|s| s.task_id.clone()).or_else(|| flag.map(|f| json!(f.task_id))),
                    "flagReason": flag.map(|f| f.reason.clone()),
                    "voucher": { "before": grp.cumulative - grp.charged, "after": grp.cumulative, "charged": grp.charged },
                });
                strip_nulls(&mut focus["group"], &["trainerGroupId", "latencyMs", "rewards"]);
                strip_nulls(&mut focus, &["taskId", "flagReason"]);
            }
        }
    }

    let key: Option<Pubkey> = channel.parse().ok();
    let (account, history) = match key {
        Some(key) => {
            let (account, history) = tokio::join!(fetch::<modelmon::Channel>(&key), channel_history(&key));
            (account.ok().flatten(), history.unwrap_or_default())
        }
        None => (None, vec![]),
    };
    let opened = history.iter().filter(|h| h.ok).last();
    let settled = tab.settled.as_ref().map(|s| {
        json!({
            "tx": s.tx,
            "amount": usd(&s.amount),
            "leader": usd(&s.leader),
            "contributors": usd(&s.contributors),
            "platform": usd(&s.platform),
            "refund": s.refund.as_deref().map_or_else(|| usd(&tab.deposit) - usd(&s.amount), usd),
        })
    });
    Ok(Some(json!({
        "channel": channel,
        "gymId": tab.gym_id,
        "trainer": tab.trainer,
        "deposit": usd(&tab.deposit),
        "cumulative": usd(&tab.cumulative),
        "reps": tab.reps,
        "groups": groups.len(),
        "flagged": tab.flags.len(),
        // The trainer's latest signed running total: a public signed message, not a secret.
        "latestVoucher": tab.signature.as_ref().map(|sig| json!({ "cumulative": usd(&tab.cumulative), "signature": sig })),
        "open": account.is_some(),
        "openTx": opened.map(|h| h.signature.clone()),
        "expiresAt": account.map(|a| a.expires_at),
        "refused": history.iter().filter(|h| !h.ok).map(|h| json!({ "signature": h.signature, "at": h.at })).collect::<Vec<_>>(),
        "settled": settled,
        "meanHistory": groups.iter().skip(groups.len().saturating_sub(40)).map(|x| json!({ "group": x.index, "mean": x.mean })).collect::<Vec<_>>(),
        "inFlight": feed.in_flight.iter().map(|r| r.rollouts).sum::<u64>(),
        "recent": recent,
        "focus": focus,
    })))
}

/// Removes keys whose value is null, as `undefined` fields vanish from JSON.
fn strip_nulls(v: &mut Value, keys: &[&str]) {
    if let Some(map) = v.as_object_mut() {
        for k in keys {
            if map.get(*k).is_some_and(Value::is_null) {
                map.remove(*k);
            }
        }
    }
}
