//! A standalone trainer that pays per rep over x402, then settles and takes a
//! sealed test. Run with the server up:
//!
//!   cargo run --bin trainer -- [--groups 24] [--budget 10] [--no-settle]
//!
//! The "model" is the scripted demo policy (not a neural network): its skill
//! rises as it trains so the reward curve moves. The 402 → channel → voucher
//! flow, the grading, the settlement and the onchain record are all real.
//! A GRPO job replaces `policy.answer` with its model's rollouts.

use anchor_client::solana_sdk::signer::Signer;
use modelmon_backend::env::{env, explorer_tx};
use modelmon_backend::faucet::fund_wallet;
use modelmon_backend::files::wallet_keypair;
use modelmon_backend::policy::{scripted_policy, SCRIPTED_PROBE};
use modelmon_backend::trainer::TrainerClient;
use rand::Rng;
use serde_json::{json, Value};

const GYM_ID: &str = "solana-transactions";

fn arg(name: &str, fallback: f64) -> f64 {
    let args: Vec<String> = std::env::args().collect();
    match args.iter().position(|a| a == &format!("--{name}")) {
        Some(i) => args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(f64::NAN),
        None => fallback,
    }
}

async fn run() -> anyhow::Result<()> {
    let groups = arg("groups", 24.0).max(0.0) as u64;
    let budget = arg("budget", 10.0);
    let wallet = wallet_keypair("trainer-cli")?;
    println!("Trainer {}", wallet.pubkey());
    fund_wallet(&wallet.pubkey(), Some(0.01), Some(budget)).await?;

    let base = env().public_url.clone();
    let mut client = TrainerClient::new(&base, wallet, GYM_ID, (budget * 1e6).round() as u64, "CLI trainer");
    let tasks = client.tasks().await?;
    println!("{} training tasks (prompts only; answers stay sealed)", tasks.len());
    if tasks.is_empty() {
        anyhow::bail!("The grader returned no training tasks.");
    }
    let mut rand: u64 = 1;
    let mut rng = move || {
        rand = rand * 48_271 % 2_147_483_647;
        rand
    };

    for step in 0..groups {
        let skill = 0.15 + 0.6 * (1.0 - (-3.0 * step as f64 / groups as f64).exp());
        let policy = scripted_policy(skill, "scripted demo policy");
        let task = &tasks[rand::thread_rng().gen_range(0..tasks.len())];
        let seeds: Vec<u64> = (0..16).map(|_| rng()).collect();
        let mut outputs = futures::future::try_join_all(seeds.iter().map(|&s| policy.answer(task, s))).await?;
        if step == groups / 3 {
            outputs[6] = SCRIPTED_PROBE.to_string(); // scripted hack attempt, labelled as such
        }
        let task_id = task["id"].as_str().unwrap_or_default().to_string();
        let r = client.grade(&task_id, &outputs, &format!("step-{step}/{task_id}")).await?;
        let flag = if r.flags.is_empty() {
            String::new()
        } else {
            format!("  🚩 {}", r.flags.iter().map(|f| format!("{}:{}", f.id, f.reason)).collect::<Vec<_>>().join(","))
        };
        let paid = r.tab.cumulative.parse::<f64>().unwrap_or(0.0) / 1e6;
        println!("step {step:>2}  {task_id}  mean {:.3}  paid ${paid:.2}{flag}", r.group_stats.mean);
    }

    if std::env::args().any(|a| a == "--no-settle") {
        let channel = client.channel.map(|c| c.to_string()).unwrap_or_else(|| "undefined".into());
        println!("Left open: channel {channel} (settle with POST /api/v1/channels/<channel>/settle)");
        return Ok(());
    }
    let s = client.settle().await?;
    println!("Settled: {}", explorer_tx(s["tx"].as_str().unwrap_or_default()));
    let res = reqwest::Client::new()
        .post(format!("{base}/api/v1/gyms/{GYM_ID}/sealed-test"))
        .json(&json!({
            "baseline": { "type": "scripted", "skill": 0.15 },
            "policy": { "type": "scripted", "skill": 0.75 },
            "record": true,
            "reps": groups * 16,
            "cost": s["amount"],
        }))
        .send()
        .await?;
    let ok = res.status().is_success();
    let t: Value = res.json().await?;
    if !ok {
        anyhow::bail!("{}", t["error"].as_str().unwrap_or("sealed test failed"));
    }
    println!(
        "Sealed test: {}% → {}% (±{}, n={})",
        t["before"]["score"], t["after"]["score"], t["after"]["ci"], t["after"]["n"]
    );
    if let Some(tx) = t["record"]["tx"].as_str() {
        println!("Improvement record: {}", explorer_tx(tx));
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("✗ {err}");
        std::process::exit(1);
    }
}
