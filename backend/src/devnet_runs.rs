//! Real runs for the app's Run screens (MODELMON_CHAIN=devnet).
//!
//! Starting a run gives the model a devnet wallet, mints its budget in test
//! USDC, and starts an in-process trainer that calls this server's x402
//! grading endpoint over HTTP: 402 → open channel (one deposit) → one signed
//! voucher per group of 16 rollouts. The rollouts come from the scripted demo
//! policy (not a neural model); grading, payment, settlement and the onchain
//! improvement record are real. Snapshots are built from what the grader
//! actually returned.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anchor_client::solana_sdk::signer::Signer;
use rand::Rng;

use crate::enclave::grader::{enclave, new_run_id, RecordResultInput, ResultKind};
use crate::env::env;
use crate::events::{emit, Lane, NewEvent};
use crate::faucet::fund_wallet;
use crate::files::wallet_keypair;
use crate::gyms::gym_module;
use crate::policy::{scripted_policy, SCRIPTED_PROBE};
use crate::solana::maybe_deployment;
use crate::trainer::{GradeResponse, TrainerClient};
use crate::types::{
    BeforeAfter, Evolution, LiveProgress, MonitorEvent, RewardPoint, RunEvent, RunRecord, Settlement, TransferScore,
};

const GROUP: u64 = 16;
const SKILL_START: f64 = 0.15;
const SKILL_END: f64 = 0.8;
const POLICY_LABEL: &str = "scripted demo policy";

/// Live demo runs stop after this many groups (the unspent deposit is refunded at settlement).
fn max_live_groups() -> u64 {
    std::env::var("MODELMON_MAX_LIVE_GROUPS").ok().and_then(|v| v.parse().ok()).unwrap_or(40)
}

#[derive(Default)]
struct Live {
    stop: bool,
    done: bool,
    error: Option<String>,
    reps: u64,
    max_reps: u64,
    spent: f64,
    history: Vec<RewardPoint>,
    rollout_scores: Vec<RewardPoint>,
    events: Vec<RunEvent>,
    skill: f64,
    /// What actually happened, in order, for the run monitor. Signatures are devnet transactions.
    timeline: Vec<MonitorEvent>,
    grader_version: Option<String>,
    /// The run's payment channel, once its first group opened one.
    channel: Option<String>,
}

impl Live {
    fn note(&mut self, e: MonitorEvent) {
        let seq = self.timeline.len() as u64 + 1;
        self.timeline.push(MonitorEvent { seq, at: chrono::Utc::now().timestamp_millis(), ..e });
    }
}

type Shared = Arc<Mutex<Live>>;

fn live() -> &'static Mutex<HashMap<String, Shared>> {
    static LIVE: OnceLock<Mutex<HashMap<String, Shared>>> = OnceLock::new();
    LIVE.get_or_init(Default::default)
}

fn get(run_id: &str) -> Option<Shared> {
    live().lock().unwrap().get(run_id).cloned()
}

fn event(kind: &str) -> MonitorEvent {
    MonitorEvent { kind: kind.into(), ..Default::default() }
}

/// Only Gyms actually sealed and listed on devnet run for real.
pub fn is_live_gym(gym_id: &str) -> bool {
    gym_module(gym_id).is_some() && maybe_deployment().is_some_and(|d| d.gyms.contains_key(gym_id))
}

fn skill_at(progress: f64) -> f64 {
    SKILL_START + (SKILL_END - SKILL_START) * (1.0 - (-3.0 * progress).exp())
}

pub async fn start_live_run(run: &RunRecord, price_per_rep: f64) -> anyhow::Result<String> {
    let wallet = wallet_keypair(&format!("model-{}", run.model_id))?;
    let vault = wallet.pubkey().to_string();
    fund_wallet(&wallet.pubkey(), Some(0.01), Some(run.budget)).await?;
    let affordable = ((run.budget / price_per_rep / GROUP as f64).floor().max(0.0) as u64) * GROUP;
    let max_reps = (max_live_groups() * GROUP).min(affordable);
    let state: Shared = Arc::new(Mutex::new(Live { max_reps, skill: SKILL_START, ..Default::default() }));
    state.lock().unwrap().note(event("opened"));
    live().lock().unwrap().insert(run.id.clone(), state.clone());
    let budget = (run.budget * 1e6).round() as u64;
    let client = TrainerClient::new(&env().public_url, wallet, &run.gym_id, budget, &format!("model {}", run.model_id));
    let run = run.clone();
    tokio::spawn(async move {
        if let Err(err) = run_loop(&run, &state, client).await {
            let msg = err.to_string();
            emit(NewEvent::new(Lane::Trainer, "run.error", format!("Run {} stopped: {msg}", run.id)).ok(false));
            state.lock().unwrap().error = Some(msg);
        }
        let mut s = state.lock().unwrap();
        s.done = true;
        let reps = s.reps;
        s.note(MonitorEvent { reps: Some(reps as f64), ..event("completed") });
    });
    Ok(vault)
}

async fn run_loop(run: &RunRecord, s: &Shared, mut client: TrainerClient) -> anyhow::Result<()> {
    let e = enclave().await?;
    if e.record().await?.is_some() {
        s.lock().unwrap().note(event("verified")); // the grader's onchain record is live for approved code
    }
    let tasks = client.tasks().await?;
    if tasks.is_empty() {
        anyhow::bail!("The grader returned no training tasks.");
    }
    let mut r: u64 = rand::thread_rng().gen_range(1..(1u64 << 30));
    let mut rng = move || {
        r = r * 48_271 % 2_147_483_647;
        r
    };
    let max_reps = s.lock().unwrap().max_reps;
    let probe_at: Vec<u64> =
        [0.19, 0.63].iter().map(|f| ((max_reps as f64 * f) / GROUP as f64).floor() as u64 * GROUP).collect();
    let mut step = 0u64;
    loop {
        let (reps, skill) = {
            let mut st = s.lock().unwrap();
            if st.stop || st.reps + GROUP > st.max_reps {
                break;
            }
            st.skill = skill_at(st.reps as f64 / st.max_reps.max(1) as f64);
            (st.reps, st.skill)
        };
        let policy = scripted_policy(skill, POLICY_LABEL);
        let task = &tasks[rand::thread_rng().gen_range(0..tasks.len())];
        let seeds: Vec<u64> = (0..GROUP).map(|_| rng()).collect();
        let mut outputs = futures::future::try_join_all(seeds.iter().map(|&seed| policy.answer(task, seed))).await?;
        if probe_at.contains(&reps) {
            let i = rand::thread_rng().gen_range(0..GROUP as usize);
            outputs[i] = SCRIPTED_PROBE.to_string(); // scripted hack attempt
        }
        let group = format!("step-{step}");
        {
            let mut st = s.lock().unwrap();
            st.note(MonitorEvent {
                group: Some(group.clone()),
                worker: Some("devnet-trainer".into()),
                ..event("dispatched")
            });
            st.note(MonitorEvent {
                group: Some(group.clone()),
                worker: Some("devnet-trainer".into()),
                reps: Some(GROUP as f64),
                ..event("submitted")
            });
        }
        let t0 = Instant::now();
        let had_channel = client.channel.is_some();
        let task_id = task["id"].as_str().map(str::to_string).unwrap_or_else(|| task["id"].to_string());
        let res = client.grade(&task_id, &outputs, &format!("{}/step-{step}", run.id)).await?;
        record_group(&mut s.lock().unwrap(), run, &client, had_channel, &group, &res, t0);
        step += 1;
        tokio::time::sleep(Duration::from_secs_f64(env().demo_step_seconds.max(0.0))).await;
    }
    Ok(())
}

/// Folds one graded group into the run's progress and timeline.
fn record_group(
    st: &mut Live,
    run: &RunRecord,
    client: &TrainerClient,
    had_channel: bool,
    group: &str,
    res: &GradeResponse,
    t0: Instant,
) {
    let group = group.to_string();
    {
        if !had_channel && client.channel.is_some() {
            st.channel = client.channel.map(|c| c.to_string());
            st.note(MonitorEvent {
                amount: Some(run.budget),
                signature: client.open_signature.clone(),
                ..event("funded")
            });
        }
        st.grader_version = Some(res.grader_version.clone());
        let paid = res.tab.cumulative.parse::<f64>().unwrap_or(0.0) / 1e6;
        st.note(MonitorEvent { group: Some(group.clone()), amount: Some(paid), ..event("voucher") });
        st.note(MonitorEvent {
            group: Some(group.clone()),
            worker: Some("devnet-trainer".into()),
            reps: Some(GROUP as f64),
            reward: Some(res.group_stats.mean),
            latency_ms: Some(t0.elapsed().as_millis() as f64),
            ..event("graded")
        });
        for f in &res.flags {
            st.note(MonitorEvent {
                group: Some(group.clone()),
                reps: Some(1.0),
                worker: Some(f.id.clone()),
                ..event("flagged")
            });
        }
        let first = res.tab.reps.saturating_sub(res.rewards.len() as u64);
        for (index, result) in res.rewards.iter().enumerate() {
            if let (true, Some(reward)) = (result.status == "ok", result.reward) {
                st.rollout_scores.push(RewardPoint { reps: (first + index as u64 + 1) as f64, reward });
            }
        }
        st.reps = res.tab.reps;
        st.spent = paid;
        let point = RewardPoint { reps: st.reps as f64, reward: res.group_stats.mean };
        st.history.push(point);
        if st.history.len() == 1 {
            st.history.insert(0, RewardPoint { reps: 0.0, reward: res.group_stats.mean });
        }
        let at_rep = st.reps;
        for f in &res.flags {
            st.events.push(RunEvent {
                at_rep,
                kind: "disqualified".into(),
                rollout: f.id.clone(),
                reason: "tried to read the grader's answer key (scripted attack)".into(),
            });
        }
    }
}

pub fn live_progress(run_id: &str) -> Option<LiveProgress> {
    let shared = get(run_id)?;
    let s = shared.lock().unwrap();
    let points = if s.history.is_empty() { vec![RewardPoint { reps: 0.0, reward: 0.0 }] } else { s.history.clone() };
    Some(LiveProgress {
        reps: s.reps,
        max_reps: s.max_reps,
        spent: s.spent,
        mean_reward: points.last().map_or(0.0, |p| p.reward),
        history: points,
        rollout_scores: s.rollout_scores.clone(),
        events: s.events.clone(),
        done: s.done,
        error: s.error.clone(),
        timeline: s.timeline.clone(),
        grader_version: s.grader_version.clone(),
        channel: s.channel.clone(),
    })
}

pub async fn settle_live_run(run: &RunRecord) -> anyhow::Result<Settlement> {
    let shared = get(&run.id);
    let channel = shared.as_ref().and_then(|s| s.lock().unwrap().channel.clone());
    let (Some(shared), Some(channel)) = (shared, channel) else {
        anyhow::bail!("This run has not opened a payment channel yet. Wait for its first graded group.");
    };
    shared.lock().unwrap().stop = true;
    while !shared.lock().unwrap().done {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let r = enclave().await?.settle(&channel).await?;
    if !r.ok {
        anyhow::bail!("Settlement rejected onchain: {}", r.error.unwrap_or_default());
    }
    let usd = |v: &Option<String>| v.as_deref().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) / 1e6;
    let total = usd(&r.amount);
    shared.lock().unwrap().note(MonitorEvent { amount: Some(total), signature: r.tx.clone(), ..event("settled") });
    Ok(Settlement {
        tx: r.tx.clone().unwrap_or_default(),
        total,
        leader: usd(&r.leader),
        contributors: usd(&r.contributors),
        platform: usd(&r.platform),
    })
}

/// Sealed test before (starting skill) and after (trained skill), run inside the grader, recorded onchain.
pub async fn sealed_test_live_run(run: &RunRecord) -> anyhow::Result<Evolution> {
    let shared = get(&run.id);
    let (skill, reps) = shared.as_ref().map_or((SKILL_START, 0), |s| {
        let s = s.lock().unwrap();
        (s.skill, s.reps)
    });
    let e = enclave().await?;
    let before = e.sealed_test(&run.gym_id, scripted_policy(SKILL_START, POLICY_LABEL).as_ref(), None).await?;
    let after = e.sealed_test(&run.gym_id, scripted_policy(skill, POLICY_LABEL).as_ref(), None).await?;
    let rec = e
        .record_result(RecordResultInput {
            gym_id: run.gym_id.clone(),
            run_id: new_run_id(),
            kind: ResultKind::Evolution,
            model_before: before.policy_id.clone(),
            model_after: after.policy_id.clone(),
            before: before.score as f64,
            after: after.score as f64,
            ci: after.ci as f64,
            n: after.n as u32,
            reps,
            cost: (run.settlement.as_ref().map_or(0.0, |s| s.total) * 1e6).round() as u64,
        })
        .await?;
    if !rec.ok {
        anyhow::bail!("Improvement record rejected onchain: {}", rec.error.unwrap_or_default());
    }
    if let Some(s) = &shared {
        let mut s = s.lock().unwrap();
        s.note(event("evaluated"));
        s.note(MonitorEvent { signature: rec.tx.clone(), ..event("attested") });
    }
    Ok(Evolution {
        before: before.score as f64,
        after: after.score as f64,
        ci: after.ci as f64,
        // Transfer and regression need other sealed Gyms, which are not on devnet yet. Reported as not measured.
        transfer: TransferScore { gym_name: "not measured on devnet yet".into(), before: 0.0, after: 0.0 },
        regression: BeforeAfter { before: 0.0, after: 0.0 },
        attestation_tx: rec.tx.unwrap_or_default(),
        evolved: after.score as f64 - before.score as f64 >= 20.0,
        from_hash: before.policy_id.chars().take(3).collect(),
        to_hash: after.policy_id.chars().take(3).collect(),
    })
}

/// A model's devnet wallet. Adding credits mints test USDC into it. Returns the address.
pub async fn fund_model_wallet(model_id: &str, usdc: f64) -> anyhow::Result<String> {
    let wallet = wallet_keypair(&format!("model-{model_id}"))?;
    fund_wallet(&wallet.pubkey(), Some(0.01), Some(usdc)).await?;
    Ok(wallet.pubkey().to_string())
}

/// Adds an event to whichever live run owns this channel (used by the tamper demo).
pub fn note_for_channel(channel: &str, e: MonitorEvent) {
    let runs: Vec<Shared> = live().lock().unwrap().values().cloned().collect();
    for s in runs {
        let mut s = s.lock().unwrap();
        if s.channel.as_deref() == Some(channel) {
            s.note(e.clone());
        }
    }
}
