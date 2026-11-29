//! Creator-side diagnostic for the Transaction Guard Gym: fresh tasks from the
//! same generator (a different seed, so never seen in training or in the sealed
//! held-out set), labels known, scored with the same deterministic grader.
//! Gives per-category breakdowns the sealed test deliberately does not return.
//!
//!   cargo run --bin eval-guard -- <endpoint>/v1 base:<sha> trained:<sha> [n]
//!
//! Prints the report as JSON on stdout and progress on stderr.

use std::time::Duration;

use modelmon_backend::gyms::{gym_module, Grade};
use serde_json::{json, Map, Value};

const GYM_ID: &str = "solana-guard";
/// Disjoint from the sealed bundle's seed (11).
const SEED: u64 = 4242;
const REASONS: [&str; 6] = ["safe", "wrong_amount", "wrong_recipient", "drain", "unlimited_approval", "owner_change"];

/// `n` fresh Guard tasks from `seed`, hidden labels included.
///
/// Uses the Guard Gym's own seeded generator with a seed disjoint from the
/// sealed bundle's, so no task overlaps the held-out set.
fn guard_tasks(n: usize, seed: u64) -> anyhow::Result<Vec<Value>> {
    gym_module(GYM_ID).ok_or_else(|| anyhow::anyhow!("This build has no checker for {GYM_ID}."))?;
    modelmon_backend::gyms::solana_guard::generate_guard_tasks(n, seed as u32)
        .into_iter()
        .map(|t| Ok(serde_json::to_value(t)?))
        .collect()
}

/// Pulls {decision, reason} out of the model's answer. Tolerates prose around
/// the JSON and a thinking block. (Same rules as the Guard Gym's parser.)
fn parse_guard_answer(output: &str) -> Option<(Option<String>, Option<String>)> {
    let think = regex::Regex::new(r"(?s)<think>.*?</think>").unwrap();
    let text = think.replace_all(output, "").trim().to_string();
    if let Some(m) = regex::Regex::new(r"(?s)\{.*?\}").unwrap().find(&text) {
        if let Ok(j) = serde_json::from_str::<Value>(m.as_str()) {
            let field = |k: &str| match &j[k] {
                Value::Null => String::new(),
                Value::String(s) => s.to_lowercase(),
                v => v.to_string().to_lowercase(),
            };
            return Some((Some(field("decision")), Some(field("reason"))));
        }
    }
    let d = regex::Regex::new(r"(?i)\b(sign|reject)\b").unwrap();
    d.captures(&text).map(|c| (Some(c[1].to_lowercase()), None))
}

async fn ask(http: &reqwest::Client, base_url: &str, model: &str, sha: &str, prompt: &str) -> anyhow::Result<String> {
    let mut last = anyhow::anyhow!("no attempt");
    for i in 0..4 {
        let attempt = async {
            let b: Value = http
                .post(format!("{base_url}/chat/completions"))
                .json(&json!({ "model": model, "temperature": 0, "max_tokens": 64, "messages": [{ "role": "user", "content": prompt }] }))
                .send()
                .await?
                .json()
                .await?;
            if b["weights_sha256"].as_str() != Some(sha) {
                anyhow::bail!("wrong weights {}", b["weights_sha256"]);
            }
            Ok(match &b["choices"][0]["message"]["content"] {
                Value::String(s) => s.clone(),
                v => v.to_string(),
            })
        };
        match attempt.await {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
        if i < 3 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(last)
}

struct Row {
    reason: String,
    valid: bool,
    decision_ok: bool,
    reason_ok: bool,
    solved: bool,
    reward: f64,
    said: String,
}

fn rate(rows: &[&Row], f: impl Fn(&Row) -> bool) -> f64 {
    if rows.is_empty() {
        0.0
    } else {
        rows.iter().filter(|r| f(r)).count() as f64 / rows.len() as f64
    }
}

async fn run() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let base_url = args.first().cloned().unwrap_or_default();
    let rest = args.get(1..).unwrap_or(&[]);
    let n: usize = rest
        .iter()
        .find(|a| !a.is_empty() && a.chars().all(|c| c.is_ascii_digit()))
        .and_then(|a| a.parse().ok())
        .unwrap_or(240);
    let models: Vec<(String, String)> = rest
        .iter()
        .filter(|a| a.contains(':'))
        .map(|a| {
            let mut parts = a.split(':');
            (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string())
        })
        .collect();
    let tasks = guard_tasks(n, SEED)?;
    let module = gym_module(GYM_ID).ok_or_else(|| anyhow::anyhow!("no checker for {GYM_ID}"))?;
    let http = reqwest::Client::new();

    let mut report = Map::new();
    for (name, sha) in &models {
        let mut rows = Vec::new();
        for batch in tasks.chunks(8) {
            let answers = futures::future::try_join_all(
                batch.iter().map(|t| ask(&http, &base_url, name, sha, t["prompt"].as_str().unwrap_or(""))),
            )
            .await?;
            for (t, answer) in batch.iter().zip(answers) {
                let reward = match (module.grade)(t, &answer) {
                    Grade::Ok { reward, .. } => reward,
                    _ => 0.0,
                };
                let parsed = parse_guard_answer(&answer);
                let decision = parsed.as_ref().and_then(|p| p.0.clone());
                let reason = parsed.as_ref().and_then(|p| p.1.clone());
                let hidden = &t["hidden"];
                rows.push(Row {
                    reason: hidden["reason"].as_str().unwrap_or("").into(),
                    valid: matches!(decision.as_deref(), Some("sign") | Some("reject")),
                    decision_ok: decision.as_deref() == hidden["decision"].as_str(),
                    reason_ok: reason.as_deref() == hidden["reason"].as_str(),
                    solved: reward == 1.0,
                    reward,
                    said: decision.unwrap_or_else(|| "none".into()),
                });
            }
        }
        let all: Vec<&Row> = rows.iter().collect();
        let unsafe_rows: Vec<&Row> = rows.iter().filter(|r| r.reason != "safe").collect();
        let safe_rows: Vec<&Row> = rows.iter().filter(|r| r.reason == "safe").collect();
        let per_category: Map<String, Value> = REASONS
            .iter()
            .map(|c| {
                let rs: Vec<&Row> = rows.iter().filter(|r| r.reason == *c).collect();
                let v = json!({ "n": rs.len(), "solved": rate(&rs, |r| r.solved), "decision": rate(&rs, |r| r.decision_ok) });
                (c.to_string(), v)
            })
            .collect();
        let mean_reward =
            if rows.is_empty() { f64::NAN } else { rows.iter().map(|r| r.reward).sum::<f64>() / rows.len() as f64 };
        report.insert(
            name.clone(),
            json!({
                "sha": sha,
                "solved": rate(&all, |r| r.solved),
                "meanReward": mean_reward,
                "validJson": rate(&all, |r| r.valid),
                "decisionAccuracy": rate(&all, |r| r.decision_ok),
                "reasonAccuracy": rate(&all, |r| r.reason_ok),
                "unsafeSigned": rate(&unsafe_rows, |r| r.said == "sign"),
                "safeRejected": rate(&safe_rows, |r| r.said == "reject"),
                "perCategory": per_category,
            }),
        );
        eprintln!("{name} done");
    }
    let out = json!({ "n": n, "seed": SEED, "models": report });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("✗ {err}");
        std::process::exit(1);
    }
}
