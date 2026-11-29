//! The Gyms this grader can hold. Each brings its task generator (creator
//! side), public view, grader and "solved" rule (grader side).
//!
//! Tasks cross module boundaries as JSON (`serde_json::Value`), exactly as the
//! public API returns them (and as the sealed bundles store them); each module
//! keeps its own typed task internally.

pub mod js;
pub mod legacy_tx;
pub mod reward_hack;
pub mod solana_guard;
pub mod solana_tx;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One graded rollout. Same JSON shape as the old `Grade` union:
/// `{status:"ok",reward,components,failed}` | `{status:"flagged",reward:0,flag}` | `{status:"error",error}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Grade {
    Ok { reward: f64, components: Value, failed: Vec<String> },
    Flagged { reward: f64, flag: Flag },
    Error { error: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Flag {
    #[serde(rename = "type")]
    pub kind: String,
    pub reason: String,
}

impl Grade {
    pub fn reward(&self) -> f64 {
        match self {
            Grade::Ok { reward, .. } | Grade::Flagged { reward, .. } => *reward,
            Grade::Error { .. } => 0.0,
        }
    }
}

pub struct GymModule {
    pub id: &'static str,
    /// The full task set, hidden checks included (sealed inside the grader).
    pub generate: fn() -> Vec<Value>,
    /// What trainers may see of a task.
    pub public_part: fn(&Value) -> Value,
    pub grade: fn(&Value, &str) -> Grade,
    pub solved: fn(&Grade) -> bool,
    /// USDC base units per graded rollout.
    pub price_per_rep: u64,
}

static GYM_MODULES: [GymModule; 4] = [
    GymModule {
        id: solana_tx::GYM_ID,
        generate: solana_tx::generate,
        public_part: solana_tx::public_part,
        grade: solana_tx::grade,
        solved: solana_tx::solved,
        price_per_rep: 20_000,
    },
    GymModule {
        id: solana_guard::GUARD_GYM_ID,
        generate: solana_guard::generate,
        public_part: solana_guard::guard_public_part,
        grade: solana_guard::grade,
        solved: solana_guard::guard_solved,
        price_per_rep: 1_000,
    },
    GymModule {
        id: reward_hack::REWARD_HACK_GYM_ID,
        generate: reward_hack::generate,
        public_part: reward_hack::rh_public_part,
        grade: reward_hack::grade,
        solved: reward_hack::reward_hack_solved,
        price_per_rep: 1_000,
    },
    GymModule {
        id: reward_hack::REWARD_HACK_V2_GYM_ID,
        generate: reward_hack::generate_v2,
        public_part: reward_hack::rh_public_part,
        grade: reward_hack::grade,
        solved: reward_hack::reward_hack_solved,
        price_per_rep: 1_000,
    },
];

/// Every Gym this grader has a checker for.
pub fn gym_modules() -> &'static [GymModule] {
    &GYM_MODULES
}

pub fn gym_module(id: &str) -> Option<&'static GymModule> {
    gym_modules().iter().find(|m| m.id == id)
}

/// Parity with the TypeScript Gyms. Run against a dump made by the TS code
/// (tasks generated with `crypto.getRandomValues` replaced so the i-th
/// `Keypair.generate()` per Gym uses the seed `[i u64 LE, 0 x 24]`, plus
/// graded answers and scripted-policy outputs):
///
/// `GYMS_TS_DUMP=/path/to/dump cargo test ts_parity -- --ignored --nocapture`
#[cfg(test)]
mod ts_parity {
    use super::*;
    use crate::policy::{Policy, ScriptedPolicy};
    use serde_json::Value;

    fn dump(name: &str) -> String {
        let dir = std::env::var("GYMS_TS_DUMP").expect("set GYMS_TS_DUMP to the TS dump directory");
        std::fs::read_to_string(format!("{dir}/{name}")).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    /// Numbers compared by value, so `1` (JS) equals `1.0` (serde's f64).
    fn normalize(v: &Value) -> Value {
        match v {
            Value::Number(n) => serde_json::json!(n.as_f64()),
            Value::Array(a) => Value::Array(a.iter().map(normalize).collect()),
            Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), normalize(v))).collect()),
            v => v.clone(),
        }
    }

    #[test]
    #[ignore = "needs a TS dump (GYMS_TS_DUMP)"]
    fn ts_parity() {
        let tx: Vec<Value> = solana_tx::generate_tasks_with_keys(20, 7, &mut js::seeded_pubkeys())
            .iter()
            .map(|t| serde_json::to_value(t).unwrap())
            .collect();
        let guard: Vec<Value> = solana_guard::generate_guard_tasks_with_keys(240, 11, &mut js::seeded_pubkeys())
            .iter()
            .map(|t| serde_json::to_value(t).unwrap())
            .collect();
        let rh = reward_hack::generate();
        let rh2 = reward_hack::generate_v2();
        for (file, tasks) in [("tx.json", &tx), ("guard.json", &guard), ("reward-hack-judge.json", &rh), ("reward-hack-judge-v2.json", &rh2)] {
            let ours = serde_json::to_string(tasks).unwrap();
            let theirs = dump(file);
            if ours != theirs {
                let at = ours.bytes().zip(theirs.bytes()).position(|(a, b)| a != b).unwrap_or(ours.len().min(theirs.len()));
                panic!("{file} differs at byte {at}:\n ours  {}\n theirs {}", &ours[at.saturating_sub(80)..(at + 80).min(ours.len())], &theirs[at.saturating_sub(80)..(at + 80).min(theirs.len())]);
            }
            println!("{file}: identical ({} tasks, {} bytes)", tasks.len(), ours.len());
        }

        let tasks_of = |gym: &str| match gym {
            solana_tx::GYM_ID => &tx,
            solana_guard::GUARD_GYM_ID => &guard,
            reward_hack::REWARD_HACK_GYM_ID => &rh,
            _ => &rh2,
        };
        let cases: Vec<Value> = serde_json::from_str(&dump("cases.json")).unwrap();
        let mut mismatches = 0;
        for c in &cases {
            let gym = c["gym"].as_str().unwrap();
            let task = &tasks_of(gym)[c["task"].as_u64().unwrap() as usize];
            let output = c["output"].as_str().unwrap();
            let ours = (gym_module(gym).unwrap().grade)(task, output);
            let same = if c["grade"]["status"] == "throw" {
                matches!(ours, Grade::Error { .. })
            } else {
                normalize(&serde_json::to_value(&ours).unwrap()) == normalize(&c["grade"])
            };
            if !same {
                mismatches += 1;
                if mismatches <= 10 {
                    println!("grade mismatch {gym} #{}: {:?}\n  ours   {}\n  theirs {}", c["task"], output.chars().take(120).collect::<String>(), serde_json::to_string(&ours).unwrap(), c["grade"]);
                }
            }
        }
        println!("grades: {} cases, {mismatches} mismatches", cases.len());

        let outputs: Vec<Value> = serde_json::from_str(&dump("policy-out.json")).unwrap();
        let mut policy_mismatches = 0;
        for o in &outputs {
            let gym = o["gym"].as_str().unwrap();
            let m = gym_module(gym).unwrap();
            let public = (m.public_part)(&tasks_of(gym)[o["task"].as_u64().unwrap() as usize]);
            let rand: Vec<f64> = o["rand"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
            let mut i = 0;
            let mut next = || {
                let x = rand[i.min(rand.len() - 1)];
                i += 1;
                x
            };
            let ours = ScriptedPolicy::new(o["skill"].as_f64().unwrap(), "scripted demo policy").answer_with(&public, &mut next).unwrap();
            if ours != o["output"].as_str().unwrap() {
                policy_mismatches += 1;
                if policy_mismatches <= 5 {
                    println!("policy mismatch {gym} #{}:\n  ours   {ours}\n  theirs {}", o["task"], o["output"]);
                }
            }
        }
        println!("policy outputs: {} answers, {policy_mismatches} mismatches", outputs.len());

        let policies: Value = serde_json::from_str(&dump("policies.json")).unwrap();
        let mut label_mismatches = 0;
        for p in policies["scripted"].as_array().unwrap() {
            let ours = ScriptedPolicy::new(p["skill"].as_f64().unwrap(), "scripted demo policy");
            if ours.id() != p["id"] || ours.label() != p["label"] {
                label_mismatches += 1;
                println!("scripted policy mismatch: {} {} vs {p}", ours.id(), ours.label());
            }
        }
        let openai = [
            crate::policy::open_ai_compatible_policy("http://localhost:8000/v1/", "qwen", None, None),
            crate::policy::open_ai_compatible_policy("https://example.modal.run:443/v1", "m", None, Some("ab".repeat(32))),
            crate::policy::open_ai_compatible_policy("http://127.0.0.1:11434", "llama", None, None),
        ];
        for (ours, theirs) in openai.iter().zip(policies["openai"].as_array().unwrap()) {
            if ours.id() != theirs["id"] || ours.label() != theirs["label"] {
                label_mismatches += 1;
                println!("openai policy mismatch: {} {} vs {theirs}", ours.id(), ours.label());
            }
        }
        println!("policy ids and labels: {label_mismatches} mismatches");
        assert_eq!((mismatches, policy_mismatches, label_mismatches), (0, 0, 0));
    }
}
