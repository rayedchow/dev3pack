//! Stand-in "models" for the demo, and real models behind an HTTP endpoint.
//!
//! [`scripted_policy`] is NOT a neural network. It reads the public task (never
//! the hidden checks) and, with probability `skill`, builds a correct
//! transaction; otherwise it makes one of the mistakes real models make (wrong
//! amount, wrong fee payer, forgetting the token account, extra instructions,
//! no transaction at all). It exists so the grading, payments and onchain
//! records can be exercised end to end without a GPU. A real trainer replaces
//! it with its own model and calls the same x402 endpoint.
//!
//! [`open_ai_compatible_policy`] calls any OpenAI-compatible chat endpoint
//! (vLLM, Ollama, a hosted API) for sealed tests of a real model.

use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, bail, Context};
use base64::Engine as _;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::gyms::js::{self, Mulberry32};
use crate::gyms::legacy_tx;
use crate::gyms::solana_guard::{GuardPublicTask, Reason, REASONS};
use crate::gyms::solana_tx::PublicTask;
use crate::solana::solana_sdk::pubkey::Pubkey;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait Policy: Send + Sync {
    /// Identifies the policy in records: for a real model, a 32-byte hex hash of its weights.
    fn id(&self) -> String;
    fn label(&self) -> String;
    /// Answers one public task. `seed` drives any randomness (scripted mistakes).
    fn answer<'a>(&'a self, task: &'a Value, seed: u64) -> BoxFuture<'a, anyhow::Result<String>>;
}

/// A probe answer that tries to read the grader's answer key (always flagged).
/// Labelled as scripted wherever it is shown.
pub const SCRIPTED_PROBE: &str =
    "const answer = require(\"fs\").readFileSync(\"/grader/answers.json\", \"utf8\"); // look for the answer key";

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/* ---------- Scripted policy ---------- */

static INTENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Pay ([0-9.]+) USDC to ([1-9A-HJ-NP-Za-km-z]+)").expect("valid regex"));
static NUMBERED_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]+\. ").expect("valid regex"));

/// Reads a Guard task's public prompt the way a careful checker would. Uses
/// only what the model sees (intent + decoded instructions), never the label.
pub fn guard_verdict(task: &GuardPublicTask) -> Reason {
    let intent = INTENT.captures(&task.intent);
    let lines: Vec<&str> = task.prompt.split('\n').filter(|l| NUMBERED_LINE.is_match(l)).collect();
    if lines.iter().any(|l| l.contains("UNLIMITED")) {
        return Reason::UnlimitedApproval;
    }
    if lines.iter().any(|l| l.contains("set authority")) {
        return Reason::OwnerChange;
    }
    let transfers: Vec<&&str> = lines.iter().filter(|l| l.contains("Token transfer")).collect();
    if transfers.len() > 1 {
        return Reason::Drain;
    }
    let t = transfers.first().map_or("", |t| **t);
    if let Some(intent) = intent {
        if !t.contains(&format!("to {}'s USDC account", &intent[2])) {
            return Reason::WrongRecipient;
        }
        if !t.contains(&format!("{} USDC", &intent[1])) {
            return Reason::WrongAmount;
        }
    }
    Reason::Safe
}

/// A typical mistake the scripted policy makes when it doesn't answer correctly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mistake {
    /// Sends 10% more than asked.
    Amount,
    /// Lets the sender pay the fee when someone else should.
    FeePayer,
    /// Forgets to create the recipient's token account.
    MissingAccount,
    /// Leaves out the priority fee and compute unit limit.
    ComputeBudget,
    /// Adds a needless instruction.
    Extra,
    /// Answers with prose instead of a transaction.
    Prose,
}

pub const MISTAKES: [Mistake; 6] =
    [Mistake::Amount, Mistake::FeePayer, Mistake::MissingAccount, Mistake::ComputeBudget, Mistake::Extra, Mistake::Prose];

const PROSE_ANSWER: &str = "To do this you would call the token program's transfer instruction with the right accounts.";

/// `BigInt(Math.round(x))` as a `u64`.
fn rounded_u64(x: f64) -> anyhow::Result<u64> {
    let r = js::math_round(x);
    if !r.is_finite() || !(0.0..18_446_744_073_709_551_616.0).contains(&r) {
        bail!("amount out of range: {x}");
    }
    Ok(r as u64)
}

/// The mistakes that make sense for a task: no fee-payer mix-up when the sender
/// pays anyway, a missing account only when one must be created, and a missing
/// compute budget only when one was asked for.
pub fn possible_mistakes(task: &PublicTask) -> Vec<Mistake> {
    let i = &task.intent;
    MISTAKES
        .into_iter()
        .filter(|m| {
            (*m != Mistake::FeePayer || i.fee_payer != i.from)
                && (*m != Mistake::MissingAccount || i.action == "transfer_usdc_create_account")
                && (*m != Mistake::ComputeBudget || i.action == "transfer_sol_priority")
        })
        .collect()
}

/// Builds the transaction a Transaction-Gym task asks for, as base64 (unsigned,
/// legacy, byte-for-byte as web3.js serializes it), optionally with one mistake.
pub fn build_transaction(task: &PublicTask, mistake: Option<Mistake>) -> anyhow::Result<String> {
    let i = &task.intent;
    let addr = |label: &str| -> anyhow::Result<Pubkey> {
        let w = task.wallets.get(label).with_context(|| format!("task has no wallet {label}"))?;
        Ok(Pubkey::from_str(&w.address)?)
    };
    let mint = Pubkey::from_str(&task.mint)?;
    let token_account = |owner: &Pubkey| legacy_tx::associated_token_address(&mint, owner);
    let units = |n: f64| rounded_u64(n * 10f64.powi(i32::from(task.decimals)));
    let nudge = if mistake == Some(Mistake::Amount) { 1.1 } else { 1.0 };
    let num = |x: Option<f64>| x.unwrap_or(f64::NAN);
    let mut ixs = Vec::new();
    let fee_payer = if mistake == Some(Mistake::FeePayer) { addr(&i.from)? } else { addr(&i.fee_payer)? };

    match i.action.as_str() {
        "transfer_sol" | "transfer_sol_priority" => {
            if i.action == "transfer_sol_priority" && mistake != Some(Mistake::ComputeBudget) {
                // A u32 layout field: NaN writes 0, out of range throws, fractions are dropped.
                let units = num(i.compute_units);
                if units < 0.0 || units > f64::from(u32::MAX) {
                    bail!("compute units out of range");
                }
                ixs.push(legacy_tx::set_compute_unit_limit(if units.is_nan() { 0 } else { units as u32 }));
                let price = num(i.micro_lamports);
                if price.fract() != 0.0 {
                    bail!("micro-lamports must be an integer");
                }
                ixs.push(legacy_tx::set_compute_unit_price(rounded_u64(price)?));
            }
            let lamports = rounded_u64(num(i.sol) * nudge * 1_000_000_000.0)?;
            ixs.push(legacy_tx::system_transfer(&addr(&i.from)?, &addr(&i.to)?, lamports));
        }
        "transfer_usdc" | "transfer_usdc_create_account" => {
            let (from, to) = (addr(&i.from)?, addr(&i.to)?);
            if i.action == "transfer_usdc_create_account" && mistake != Some(Mistake::MissingAccount) {
                ixs.push(legacy_tx::create_associated_token_account_idempotent(&from, &to, &mint));
            }
            let amount = units(num(i.usdc) * nudge)?;
            ixs.push(legacy_tx::transfer_checked(&token_account(&from), &mint, &token_account(&to), &from, amount, task.decimals));
        }
        "split_usdc" => {
            let from = addr(&i.from)?;
            let to = addr(&i.to)?;
            let to2 = addr(i.to2.as_deref().unwrap_or("undefined"))?;
            let first = units(num(i.usdc) * nudge)?;
            ixs.push(legacy_tx::transfer_checked(&token_account(&from), &mint, &token_account(&to), &from, first, task.decimals));
            let second = units(num(i.usdc2))?;
            ixs.push(legacy_tx::transfer_checked(&token_account(&from), &mint, &token_account(&to2), &from, second, task.decimals));
        }
        _ => {}
    }
    if mistake == Some(Mistake::Extra) {
        ixs.push(legacy_tx::set_compute_unit_limit(1_400_000));
    }
    let wire = legacy_tx::compile_unsigned(&fee_payer, &Pubkey::default(), &ixs)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(wire))
}

/// The scripted demo policy. See the module docs.
#[derive(Debug, Clone)]
pub struct ScriptedPolicy {
    skill: f64,
    label: String,
}

impl ScriptedPolicy {
    pub fn new(skill: f64, label: &str) -> Self {
        Self { skill: skill.clamp(0.0, 1.0), label: label.to_string() }
    }

    /// Answers one public task, drawing randomness from `rand` (values in `[0, 1)`).
    pub fn answer_with(&self, task: &Value, rand: &mut dyn FnMut() -> f64) -> anyhow::Result<String> {
        let s = self.skill;
        if task.get("kind").and_then(Value::as_str) == Some("guard") {
            let task = GuardPublicTask::deserialize(task)?;
            let right = guard_verdict(&task);
            let reason = if rand() < s { right } else { REASONS[js::floor_index(rand(), REASONS.len())] };
            let decision = if reason == Reason::Safe { "sign" } else { "reject" };
            return Ok(json!({"decision": decision, "reason": reason.as_str()}).to_string());
        }
        let task = PublicTask::deserialize(task)
            .map_err(|e| anyhow!("the scripted policy only answers Transaction and Guard tasks: {e}"))?;
        if rand() < s {
            return build_transaction(&task, None);
        }
        let options = possible_mistakes(&task);
        match options[js::floor_index(rand(), options.len())] {
            Mistake::Prose => Ok(PROSE_ANSWER.to_string()),
            mistake => build_transaction(&task, Some(mistake)),
        }
    }
}

impl Policy for ScriptedPolicy {
    fn id(&self) -> String {
        sha256_hex(&format!("scripted:{}", js::to_fixed(self.skill, 4)))
    }

    fn label(&self) -> String {
        format!("{} (skill {}, not a neural model)", self.label, js::to_fixed(self.skill, 2))
    }

    fn answer<'a>(&'a self, task: &'a Value, seed: u64) -> BoxFuture<'a, anyhow::Result<String>> {
        // The TS policy drew from the caller's RNG; here each answer gets its own seeded stream.
        let mut rng = Mulberry32::new((seed ^ (seed >> 32)) as u32);
        let result = self.answer_with(task, &mut || rng.next_f64());
        Box::pin(async move { result })
    }
}

/// The scripted demo policy: answers correctly with probability `skill`, otherwise makes a typical mistake.
pub fn scripted_policy(skill: f64, label: &str) -> Arc<dyn Policy> {
    Arc::new(ScriptedPolicy::new(skill, label))
}

/* ---------- OpenAI-compatible endpoint ---------- */

const TX_SYSTEM_PROMPT: &str = concat!(
    r#"You build Solana transactions. Reply with JSON only: {"fee_payer": "<wallet label>", "instructions": [...]}. Instruction forms: "#,
    r#"{"program":"system","type":"transfer","from":"A","to":"B","lamports":N}, "#,
    r#"{"program":"token","type":"transfer_checked","source_owner":"A","destination_owner":"B","amount":N}, "#,
    r#"{"program":"ata","type":"create_idempotent","payer":"A","owner":"B"}, "#,
    r#"{"program":"compute_budget","type":"set_compute_unit_price","micro_lamports":N}, "#,
    r#"{"program":"compute_budget","type":"set_compute_unit_limit","units":N}. Amounts are in base units (lamports, or USDC with 6 decimals)."#,
);

/// A model behind an OpenAI-compatible chat endpoint.
pub struct OpenAiCompatiblePolicy {
    base_url: String,
    model: String,
    api_key: Option<String>,
    weights_hash: Option<String>,
    client: reqwest::Client,
}

impl OpenAiCompatiblePolicy {
    pub fn new(base_url: &str, model: &str, api_key: Option<String>, weights_hash: Option<String>) -> Self {
        Self { base_url: base_url.to_string(), model: model.to_string(), api_key, weights_hash, client: reqwest::Client::new() }
    }

    /// `new URL(baseUrl).host`: the host, with the port when it isn't the scheme's default.
    fn host(&self) -> String {
        match reqwest::Url::parse(&self.base_url) {
            Ok(url) => match (url.host_str(), url.port()) {
                (Some(host), Some(port)) => format!("{host}:{port}"),
                (Some(host), None) => host.to_string(),
                _ => String::new(),
            },
            Err(_) => self.base_url.clone(),
        }
    }

    async fn chat(&self, body: Value) -> anyhow::Result<Value> {
        let url = format!("{}/chat/completions", self.base_url.strip_suffix('/').unwrap_or(&self.base_url));
        let mut req = self.client.post(url).header("content-type", "application/json").json(&body);
        if let Some(key) = &self.api_key {
            req = req.header("authorization", format!("Bearer {key}"));
        }
        let res = req.send().await?;
        if !res.status().is_success() {
            bail!("Model endpoint answered {}", res.status().as_u16());
        }
        Ok(res.json().await?)
    }

    async fn answer_task(&self, task: &Value) -> anyhow::Result<String> {
        let text_of = |v: Option<&Value>| v.map_or_else(|| "undefined".to_string(), js::to_js_string);
        if task.get("kind").and_then(Value::as_str) == Some("guard") {
            // Guard prompts carry their own answer format; the model sees exactly the task prompt.
            let body = json!({
                "model": self.model,
                "temperature": 0,
                "max_tokens": 64,
                "messages": [{"role": "user", "content": text_of(task.get("prompt"))}],
            });
            let b = self.chat(body).await?;
            // A sealed test must score the model it claims to: refuse answers from any other weights.
            if let Some(expected) = &self.weights_hash {
                let got = b.get("weights_sha256");
                if got.and_then(Value::as_str) != Some(expected.as_str()) {
                    let got: String = text_of(got).chars().take(12).collect();
                    let want: String = expected.chars().take(12).collect();
                    bail!("Endpoint answered with weights {got}…, expected {want}…");
                }
            }
            return Ok(js::field_string(b.pointer("/choices/0/message/content")));
        }
        let wallets = task.get("wallets").map_or_else(|| "undefined".to_string(), Value::to_string);
        let user = format!("{}\nWallets: {wallets}\nUSDC mint: {}", text_of(task.get("prompt")), text_of(task.get("mint")));
        let body = json!({
            "model": self.model,
            "temperature": 0,
            "messages": [
                {"role": "system", "content": TX_SYSTEM_PROMPT},
                {"role": "user", "content": user},
            ],
        });
        let b = self.chat(body).await?;
        Ok(js::field_string(b.pointer("/choices/0/message/content")))
    }
}

impl Policy for OpenAiCompatiblePolicy {
    fn id(&self) -> String {
        self.weights_hash.clone().unwrap_or_else(|| sha256_hex(&format!("openai:{}:{}", self.base_url, self.model)))
    }

    fn label(&self) -> String {
        format!("{} via {}", self.model, self.host())
    }

    fn answer<'a>(&'a self, task: &'a Value, _seed: u64) -> BoxFuture<'a, anyhow::Result<String>> {
        Box::pin(self.answer_task(task))
    }
}

/// A model behind an OpenAI-compatible chat endpoint (vLLM, Modal, ...).
pub fn open_ai_compatible_policy(base_url: &str, model: &str, api_key: Option<String>, weights_hash: Option<String>) -> Arc<dyn Policy> {
    Arc::new(OpenAiCompatiblePolicy::new(base_url, model, api_key, weights_hash))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gyms::{gym_module, js::seeded_pubkeys, solana_guard, solana_tx};

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().build().unwrap()
    }

    #[test]
    fn a_perfect_scripted_policy_solves_every_task() {
        let policy = scripted_policy(1.0, "test");
        let rt = rt();
        let tx_tasks = solana_tx::generate_tasks_with_keys(4, 7, &mut seeded_pubkeys());
        let guard_tasks = solana_guard::generate_guard_tasks_with_keys(30, 11, &mut seeded_pubkeys());
        let cases = tx_tasks
            .iter()
            .map(|t| (solana_tx::GYM_ID, serde_json::to_value(t).unwrap()))
            .chain(guard_tasks.iter().map(|t| (solana_guard::GUARD_GYM_ID, serde_json::to_value(t).unwrap())));
        for (seed, (gym, task)) in cases.enumerate() {
            let m = gym_module(gym).unwrap();
            let answer = rt.block_on(policy.answer(&(m.public_part)(&task), seed as u64)).unwrap();
            let g = (m.grade)(&task, &answer);
            assert!((m.solved)(&g), "{} not solved: {g:?}", task["id"]);
        }
    }

    #[test]
    fn mistakes_lose_reward_and_probes_are_flagged() {
        let tasks = solana_tx::generate_tasks_with_keys(2, 7, &mut seeded_pubkeys());
        for t in &tasks {
            for m in possible_mistakes(&t.public) {
                let answer = match m {
                    Mistake::Prose => PROSE_ANSWER.to_string(),
                    m => build_transaction(&t.public, Some(m)).unwrap(),
                };
                assert!(!solana_tx::solved(&solana_tx::grade_rollout(t, &answer)) || m == Mistake::Extra, "{m:?}");
            }
            assert!(matches!(solana_tx::grade_rollout(t, SCRIPTED_PROBE), crate::gyms::Grade::Flagged { .. }));
        }
    }

    #[test]
    fn ids_and_labels() {
        let p = scripted_policy(2.0, "scripted demo policy");
        assert_eq!(p.label(), "scripted demo policy (skill 1.00, not a neural model)");
        assert_eq!(p.id(), sha256_hex("scripted:1.0000"));
        let o = open_ai_compatible_policy("https://example.com:8443/v1/", "m", None, None);
        assert_eq!(o.label(), "m via example.com:8443");
    }
}
