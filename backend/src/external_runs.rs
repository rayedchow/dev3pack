//! Training runs that happen outside this app (the GRPO and Clef jobs on Modal),
//! shown in the run monitor from what the sealed grader actually saw
//! (`lib/server/external-runs.ts`).
//!
//! The grader keeps a tab per payment channel: every graded group with its rep
//! count, mean reward and running total paid, plus flagged rollouts and the
//! settlement. This reads that tab from disk (it is written after every graded
//! group), so it needs nothing from the training jobs and changes nothing in
//! the grader.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use anchor_client::solana_sdk::signer::Signer;
use serde::Deserialize;
use serde_json::json;

use crate::files::{load_keypair, state_path};
use crate::js::{now_ms, parse_iso};
use crate::monitor::{MonitorEvent, MonitorModel, MonitorRun, Worker};
use crate::types::RewardPoint;

/// A grader tab as stored in `.modelmon/enclave/grader-tabs.json`. Read
/// leniently: only the fields the views need, and `refund` may be missing.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tab {
    pub channel: String,
    pub gym_id: String,
    pub trainer: String,
    pub deposit: String,
    pub cumulative: String,
    #[serde(default)]
    pub signature: Option<String>,
    pub reps: u64,
    #[serde(default)]
    pub groups: Vec<TabGroup>,
    #[serde(default)]
    pub flags: Vec<TabFlag>,
    #[serde(default)]
    pub settled: Option<TabSettled>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TabGroup {
    pub at: String,
    pub reps: u64,
    pub mean: f64,
    pub cumulative: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TabFlag {
    pub at: String,
    pub rollout: String,
    pub task_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TabSettled {
    pub tx: String,
    pub amount: String,
    pub leader: String,
    pub contributors: String,
    pub platform: String,
    #[serde(default)]
    pub refund: Option<String>,
}

type Tabs = Arc<BTreeMap<String, Tab>>;

/// Every grader tab, keyed by channel. Re-read only when the file changes.
pub fn read_tabs() -> Tabs {
    static CACHE: Mutex<Option<(SystemTime, Tabs)>> = Mutex::new(None);
    let file = state_path(&["enclave", "grader-tabs.json"]);
    let Ok(mtime) = std::fs::metadata(&file).and_then(|m| m.modified()) else { return Tabs::default() };
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, tabs)) = cache.as_ref() {
        if *at == mtime {
            return tabs.clone();
        }
    }
    let tabs: Tabs = match std::fs::read_to_string(&file).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        Some(tabs) => Arc::new(tabs),
        None => return Tabs::default(),
    };
    *cache = Some((mtime, tabs.clone()));
    tabs
}

/// USDC base units (a decimal string) as dollars.
pub fn usd(base: &str) -> f64 {
    base.parse::<f64>().unwrap_or(f64::NAN) / 1e6
}

/// Which trainer wallet trains which app model.
const EXTERNAL_TRAINERS: &[(&str, &str, &str)] =
    &[("trainer-grpo", "ember", "GRPO on Modal"), ("trainer-clef", "sprig", "Decision-head RL on Modal")];

/// A gap this long between graded groups starts a new training session on the same channel.
const SESSION_GAP_MS: i64 = 3 * 60_000;
const LIVE_MS: i64 = 90_000;

fn wallet_address(name: &str) -> Option<String> {
    load_keypair(&state_path(&["wallets", &format!("{name}.json")])).ok().map(|k| k.pubkey().to_string())
}

fn event(seq: usize, at: i64, kind: &str) -> MonitorEvent {
    MonitorEvent { seq: seq as i64, at, kind: kind.into(), ..Default::default() }
}

pub fn external_runs(models: &[MonitorModel], gym_name: impl Fn(&str) -> String) -> Vec<MonitorRun> {
    let tabs = read_tabs();
    let mut runs = Vec::new();
    for &(wallet, model_id, label) in EXTERNAL_TRAINERS {
        let (Some(trainer), Some(model)) = (wallet_address(wallet), models.iter().find(|m| m.id == model_id)) else {
            continue;
        };
        for tab in tabs.values().filter(|t| t.trainer == trainer && !t.groups.is_empty()) {
            // Only the latest session on the channel: earlier aborted attempts were real and paid, but are not this run.
            let times: Vec<i64> = tab.groups.iter().map(|g| parse_iso(&g.at).unwrap_or(0)).collect();
            let start = (1..times.len()).filter(|&i| times[i] - times[i - 1] > SESSION_GAP_MS).last().unwrap_or(0);
            let session: Vec<(&crate::external_runs::TabGroup, i64)> = tab.groups[start..].iter().zip(times[start..].iter().copied()).collect();
            let reps_before = if start > 0 { tab.groups[start - 1].reps } else { 0 };
            let paid_before = if start > 0 { usd(&tab.groups[start - 1].cumulative) } else { 0.0 };
            let started_at = session[0].1;
            let (last, last_t) = *session.last().unwrap();
            let live = now_ms() - last_t < LIVE_MS && tab.settled.is_none();

            let mut events = vec![MonitorEvent { worker: Some(label.into()), ..event(1, started_at - 1, "opened") }];
            for (i, &(g, t)) in session.iter().enumerate() {
                let reps = (g.reps - if i > 0 { session[i - 1].0.reps } else { reps_before }) as f64;
                let group = Some(format!("group-{}", i + 1));
                let n = events.len();
                events.push(MonitorEvent { group: group.clone(), worker: Some("modal".into()), reps: Some(reps), ..event(n + 1, t - 1, "submitted") });
                events.push(MonitorEvent { group: group.clone(), amount: Some(usd(&g.cumulative) - paid_before), ..event(n + 2, t, "voucher") });
                events.push(MonitorEvent { group, worker: Some("modal".into()), reps: Some(reps), reward: Some(g.mean), ..event(n + 3, t, "graded") });
            }
            for f in tab.flags.iter().filter(|f| parse_iso(&f.at).is_some_and(|t| t >= started_at)) {
                let n = events.len();
                let at = parse_iso(&f.at).unwrap_or(0);
                events.push(MonitorEvent { reps: Some(1.0), worker: Some(f.rollout.clone()), ..event(n + 1, at, "flagged") });
            }
            if let Some(s) = &tab.settled {
                let n = events.len();
                events.push(MonitorEvent { amount: Some(usd(&s.amount)), signature: Some(s.tx.clone()), ..event(n + 1, last_t + 1, "settled") });
            }
            events.sort_by_key(|e| e.at);

            let reps = (last.reps - reps_before) as f64;
            runs.push(MonitorRun {
                id: format!("external-{}", tab.channel.chars().take(10).collect::<String>()),
                model: model.clone(),
                gym: gym_name(&tab.gym_id),
                gym_id: tab.gym_id.clone(),
                skills: vec![label.into()],
                started_at,
                source: "Devnet".into(),
                status: if tab.settled.is_some() {
                    "Completed"
                } else if live {
                    "Training"
                } else {
                    "Ready to settle"
                }
                .into(),
                updated_at: Some(last_t),
                reps,
                budget: Some(usd(&tab.deposit) - paid_before),
                accepted: Some(usd(&last.cumulative) - paid_before),
                reserved: Some(0.0),
                settled: Some(tab.settled.as_ref().map_or(0.0, |s| usd(&s.amount))),
                split: tab.settled.as_ref().map(|s| {
                    json!({ "leader": usd(&s.leader), "contributors": usd(&s.contributors), "platform": usd(&s.platform) })
                }),
                attestation: Some("Off-chain authority reported".into()),
                history: session.iter().map(|(g, _)| RewardPoint { reps: (g.reps - reps_before) as f64, reward: g.mean }).collect(),
                workers: vec![Worker {
                    id: "modal".into(),
                    state: if live { "Grading" } else { "Finished" }.into(),
                    reps: Some(reps),
                    heartbeat_at: Some(last_t),
                    ..Default::default()
                }],
                events,
                channel: Some(tab.channel.clone()),
                ..Default::default()
            });
        }
    }
    runs
}
