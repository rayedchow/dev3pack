//! Run types shared by the app layer (`service`, `monitor`) and the devnet
//! runtime (`devnet_runs`). They serialize exactly like the frontend's
//! `lib/types.ts` and `lib/run-monitor.ts` (camelCase JSON).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RewardPoint {
    pub reps: f64,
    pub reward: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunEvent {
    pub at_rep: u64,
    /// Always "disqualified" today.
    pub kind: String,
    pub rollout: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settlement {
    pub tx: String,
    pub total: f64,
    pub leader: f64,
    pub contributors: f64,
    pub platform: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferScore {
    pub gym_name: String,
    pub before: f64,
    pub after: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BeforeAfter {
    pub before: f64,
    pub after: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evolution {
    pub from_hash: String,
    pub to_hash: String,
    pub before: f64,
    pub after: f64,
    pub ci: f64,
    pub transfer: TransferScore,
    pub regression: BeforeAfter,
    pub attestation_tx: String,
    pub evolved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRecord {
    pub id: String,
    pub gym_id: String,
    pub model_id: String,
    pub budget: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grader_version: Option<String>,
    pub vault: String,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settlement: Option<Settlement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evolution: Option<Evolution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
}

/// One step on the run monitor's timeline (`MonitorEvent` in `lib/run-monitor.ts`).
/// `kind` is one of the `eventLabels` keys ("graded", "voucher", "settled", ...).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorEvent {
    pub seq: u64,
    /// Unix milliseconds.
    pub at: i64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trainer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

/// What a live devnet run has actually done so far (`liveProgress` in the old
/// `devnet-runs.ts`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveProgress {
    pub reps: u64,
    pub max_reps: u64,
    pub spent: f64,
    pub mean_reward: f64,
    pub history: Vec<RewardPoint>,
    pub rollout_scores: Vec<RewardPoint>,
    pub events: Vec<RunEvent>,
    pub done: bool,
    pub error: Option<String>,
    pub timeline: Vec<MonitorEvent>,
    pub grader_version: Option<String>,
    pub channel: Option<String>,
}
