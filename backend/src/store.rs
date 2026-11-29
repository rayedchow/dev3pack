//! The in-memory app database (`lib/store.ts`): models and runs. It resets
//! when the server restarts. Replace with a real database plus the onchain
//! registry when the backend becomes fully real.

use std::sync::{Mutex, MutexGuard, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::chain::fake_address;
use crate::js::iso;
use crate::types::RunRecord;

/// One sealed-test result. A model collects these over its post-training life.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Eval {
    pub gym_id: String,
    /// ISO timestamp of the sealed test.
    pub at: String,
    pub score: f64,
    /// Checkpoint that was tested.
    pub hash: String,
    pub attestation_tx: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrainingDefaults {
    pub difficulty: String,
    pub rollouts: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub trainer: String,
    pub id: String,
    pub name: String,
    /// Short content hash of the current checkpoint.
    pub hash: String,
    pub base: String,
    /// "sprig" | "bough".
    pub stage: String,
    /// A bot head (`{bot}`) or a legacy palette, as the client sent it.
    pub look: Value,
    /// Each model pays for its own training from its own payment-channel vault.
    pub vault: String,
    /// USDC currently available in the vault. Budgets of running runs are held out of this.
    pub credits: f64,
    pub evals: Vec<Eval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub training_defaults: Option<TrainingDefaults>,
}

pub struct Db {
    /// Insertion-ordered, like a JavaScript `Map`.
    pub models: Vec<Model>,
    pub runs: Vec<RunRecord>,
    pub next_run: u64,
}

impl Db {
    pub fn model(&self, id: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.id == id)
    }
    pub fn model_mut(&mut self, id: &str) -> Option<&mut Model> {
        self.models.iter_mut().find(|m| m.id == id)
    }
    pub fn run(&self, id: &str) -> Option<&RunRecord> {
        self.runs.iter().find(|r| r.id == id)
    }
    pub fn run_mut(&mut self, id: &str) -> Option<&mut RunRecord> {
        self.runs.iter_mut().find(|r| r.id == id)
    }
}

/// Past sealed tests for a seeded model: (gym, month in 2026, score).
fn history(id: &str, points: &[(&str, u32, f64)]) -> Vec<Eval> {
    points
        .iter()
        .enumerate()
        .map(|(i, &(gym_id, month, score))| {
            let day = 6 + ((i as u32 * 5) % 20);
            let at = chrono::NaiveDate::from_ymd_opt(2026, month, day)
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .map(|d| d.and_utc().timestamp_millis())
                .unwrap_or_default();
            Eval {
                gym_id: gym_id.into(),
                at: iso(at),
                score,
                hash: fake_address(&format!("{id}:{i}"))[..3].to_lowercase(),
                attestation_tx: fake_address(&format!("attest:{id}:{i}")),
            }
        })
        .collect()
}

fn seed(id: &str, name: &str, bot: &str, credits: f64, evals: Vec<Eval>) -> Model {
    Model {
        trainer: "local".into(),
        id: id.into(),
        name: name.into(),
        hash: evals.last().map_or_else(|| "a1c".to_string(), |e| e.hash.clone()),
        base: name.into(),
        stage: "sprig".into(),
        look: json!({ "bot": bot }),
        vault: fake_address(&format!("vault:{id}")),
        credits,
        evals,
        training_defaults: None,
    }
}

fn seed_models() -> Vec<Model> {
    vec![
        // Being post-trained for real on the sealed Transaction Guard Gym (decision head only).
        seed("sprig", "Clef Flash", "mote", 420.0, vec![]),
        // Being post-trained for real with GRPO on the sealed Transaction Guard Gym.
        seed("ember", "Qwen2.5-1.5B-Instruct", "relay", 1250.5, vec![]),
        seed(
            "quill",
            "Mistral Small 4",
            "prism",
            86.2,
            history("quill", &[("contract-review", 10, 31.0), ("contract-review", 11, 44.0), ("legal-research", 11, 12.0)]),
        ),
    ]
}

/// The app database for this process.
pub fn db() -> MutexGuard<'static, Db> {
    static DB: OnceLock<Mutex<Db>> = OnceLock::new();
    DB.get_or_init(|| Mutex::new(Db { models: seed_models(), runs: Vec::new(), next_run: 1 }))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A public demo profile with stable bot IDs across checkpoints and Gyms.
pub struct RivalBot {
    pub id: &'static str,
    pub name: &'static str,
    pub trainer: &'static str,
    pub head: &'static str,
    pub results: &'static [(&'static str, f64)],
}

pub const RIVAL_BOTS: &[RivalBot] = &[
    RivalBot {
        id: "orchard-c44",
        name: "Clover",
        trainer: "orchard.sol",
        head: "pip",
        results: &[("solana-transactions", 84.0), ("repo-repair", 66.0)],
    },
    RivalBot { id: "tidepool-19b", name: "Buoy", trainer: "tidepool.sol", head: "rivet", results: &[("solana-transactions", 73.0)] },
    RivalBot { id: "moss-e02", name: "Mica", trainer: "moss.sol", head: "quill", results: &[("solana-transactions", 58.0)] },
    RivalBot { id: "lantern-5aa", name: "Wick", trainer: "lantern.sol", head: "rivet", results: &[("spreadsheets", 52.0)] },
];
