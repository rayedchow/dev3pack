//! Everything the app's product routes do (`lib/service.ts`): models, credits,
//! runs, settlement, sealed tests and the league. Routes stay thin; the rules
//! live here.
//!
//! In mock mode runs are simulated (`sim`) and the chain is invented
//! (`chain`). In devnet mode (`env::is_devnet()`), models get real devnet
//! wallets and runs at live Gyms go through `devnet_runs`: real payments, the
//! sealed grader and onchain records.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::catalog::{bot_for_look, gym_by_id, gyms, is_difficulty, is_pet_look, model_card, Gym};
use crate::chain::{self, SPLIT};
use crate::devnet_runs::{fund_model_wallet, is_live_gym, live_progress, sealed_test_live_run, settle_live_run, start_live_run};
use crate::env::is_devnet;
use crate::http::{ApiError, ApiResult};
use crate::js::{self, iso, now_ms, thousands};
use crate::sim::{self, new_hash, sealed_test, RunSnapshot, BASELINE};
use crate::store::{db, Eval, Model, TrainingDefaults, RIVAL_BOTS};
use crate::types::{Evolution, RunRecord, Settlement};

pub const MIN_BUDGET: f64 = 10.0;
pub const MAX_BUDGET: f64 = 1000.0;
pub const MAX_DEPOSIT: f64 = 10000.0;

fn money(n: f64) -> f64 {
    js::round(n * 100.0) / 100.0
}

/// Live (devnet) runs report what the grader actually returned; the rest are simulated.
fn snapshot(run: &RunRecord, gym: &Gym) -> RunSnapshot {
    let progress = if run.live == Some(true) { live_progress(&run.id) } else { None };
    let Some(p) = progress else { return sim::snapshot(run, gym) };
    RunSnapshot {
        run: run.clone(),
        status: if run.settlement.is_some() {
            "settled"
        } else if p.done {
            "budget-spent"
        } else {
            "training"
        },
        reps: p.reps,
        max_reps: p.max_reps,
        spent: p.spent,
        leader_earned: p.spent * SPLIT.leader,
        mean_reward: p.mean_reward,
        history: p.history,
        events: p.events,
    }
}

fn run_not_found() -> ApiError {
    ApiError::not_found("That run does not exist. Runs are cleared when the server restarts.")
}

fn must_get_run(id: &str) -> ApiResult<(RunRecord, &'static Gym)> {
    let run = db().run(id).cloned().ok_or_else(run_not_found)?;
    let gym = gym_by_id(&run.gym_id).ok_or_else(|| ApiError::not_found("The Gym for this run no longer exists."))?;
    Ok((run, gym))
}

fn model_not_found() -> ApiError {
    ApiError::not_found("That model does not exist.")
}

fn amount(value: Option<&Value>, min: f64, max: f64, what: &str) -> ApiResult<f64> {
    let n = js::to_number(value);
    if !n.is_finite() || n < min || n > max {
        return Err(ApiError::bad_request(format!("Set {what} between ${} and ${}.", js::num_str(min), thousands(max as i64))));
    }
    Ok(money(n))
}

/* ---------- Models ---------- */

pub fn list_models() -> Vec<Model> {
    db().models.clone()
}

pub fn get_model(id: &str) -> ApiResult<Model> {
    db().model(id).cloned().ok_or_else(model_not_found)
}

fn handle_ok(handle: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"^[a-z0-9][a-z0-9._-]{0,31}$").unwrap()).is_match(handle)
}

fn open_base(base: &str) -> bool {
    matches!(base, "Open 3B model" | "Open 7B model" | "Open 14B model" | "Open 32B model")
}

pub async fn create_model(input: &Value) -> ApiResult<Model> {
    let name = input.get("name").and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    if js::len(&name) < 2 || js::len(&name) > 48 {
        return Err(ApiError::bad_request("Give the model a name of 2 to 48 characters."));
    }
    let trainer = match input.get("trainer") {
        None => "local".to_string(),
        Some(Value::String(s)) => s.trim().to_lowercase(),
        Some(_) => String::new(),
    };
    if !handle_ok(&trainer) {
        return Err(ApiError::bad_request("Use a trainer handle of 1–32 letters, digits, periods, dashes or underscores."));
    }
    let lower = name.to_lowercase();
    if ranking_bots().iter().any(|m| m.trainer == trainer && m.name.to_lowercase() == lower) {
        return Err(ApiError::new(409, format!("You already have a model called {name}. Pick a different name.")));
    }
    let base = match input.get("base") {
        Some(Value::String(b)) if model_card(b).is_some() || open_base(b) => b.clone(),
        _ => return Err(ApiError::bad_request("Choose a base model.")),
    };
    if !is_pet_look(input.get("look")) {
        return Err(ApiError::bad_request("Choose how the model looks."));
    }
    let deposit = match input.get("deposit") {
        None => 0.0,
        Some(Value::String(s)) if s.is_empty() => 0.0,
        value => amount(value, 0.0, MAX_DEPOSIT, "the first deposit")?,
    };

    let id = format!("model-{}", js::uuid());
    let vault = if is_devnet() {
        // Every model gets its own devnet wallet; the first deposit is minted as test USDC.
        fund_model_wallet(&id, deposit)
            .await
            .map_err(|e| ApiError::new(502, format!("Could not create the model's devnet wallet: {e}")))?
    } else {
        let vault = chain::create_vault(&id);
        if deposit > 0.0 {
            chain::deposit(&vault);
        }
        vault
    };
    let model = Model {
        hash: new_hash(&format!("{id}:{name}")),
        id,
        name,
        trainer,
        base,
        stage: "sprig".into(),
        look: input["look"].clone(),
        vault,
        credits: deposit,
        evals: vec![],
        training_defaults: None,
    };
    db().models.push(model.clone());
    Ok(model)
}

pub fn configure_model(id: &str, input: &Value) -> ApiResult<Model> {
    let model = get_model(id)?;
    let Some(values) = input.as_object().or_else(|| input.as_array().map(|_| empty_object())) else {
        return Err(ApiError::bad_request("Provide the model settings."));
    };
    let name = values.get("name").and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    if js::len(&name) < 2 || js::len(&name) > 48 {
        return Err(ApiError::bad_request("Give the model a name of 2 to 48 characters."));
    }
    let lower = name.to_lowercase();
    if ranking_bots().iter().any(|b| b.id != id && b.trainer == model.trainer && b.name.to_lowercase() == lower) {
        return Err(ApiError::new(409, "This trainer already has a model with that name."));
    }
    if !is_pet_look(values.get("look")) {
        return Err(ApiError::bad_request("Choose a bot head."));
    }
    let difficulty = values.get("difficulty").and_then(Value::as_str).filter(|d| is_difficulty(d));
    let Some(difficulty) = difficulty else { return Err(ApiError::bad_request("Choose a supported difficulty.")) };
    let rollouts = values.get("rollouts").and_then(Value::as_f64).filter(|r| [4.0, 8.0, 16.0, 32.0].contains(r));
    let Some(rollouts) = rollouts else { return Err(ApiError::bad_request("Choose a supported rollout count.")) };

    let mut store = db();
    let model = store.model_mut(id).ok_or_else(model_not_found)?;
    model.name = name;
    model.look = values["look"].clone();
    model.training_defaults = Some(TrainingDefaults { difficulty: difficulty.to_string(), rollouts });
    Ok(model.clone())
}

fn empty_object() -> &'static Map<String, Value> {
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(Map::new)
}

pub async fn add_credits(id: &str, input: &Value) -> ApiResult<Model> {
    let model = get_model(id)?;
    let value = amount(input.get("amount"), 1.0, MAX_DEPOSIT, "the deposit")?;
    let mut vault = model.vault.clone();
    if is_devnet() {
        // Real deposit: test USDC minted into the model's devnet wallet.
        vault = fund_model_wallet(&model.id, value)
            .await
            .map_err(|e| ApiError::new(502, format!("Could not fund the model's devnet wallet: {e}")))?;
    } else {
        chain::deposit(&model.vault);
    }
    let mut store = db();
    let model = store.model_mut(id).ok_or_else(model_not_found)?;
    model.vault = vault;
    model.credits = money(model.credits + value);
    Ok(model.clone())
}

/* ---------- Runs ---------- */

pub fn list_runs() -> Vec<RunSnapshot> {
    let runs = db().runs.clone();
    let mut out: Vec<RunSnapshot> =
        runs.iter().filter_map(|run| gym_by_id(&run.gym_id).map(|gym| snapshot(run, gym))).collect();
    out.sort_by(|a, b| b.run.started_at.cmp(&a.run.started_at));
    out
}

pub fn get_run(id: &str) -> ApiResult<RunSnapshot> {
    let (run, gym) = must_get_run(id)?;
    Ok(snapshot(&run, gym))
}

pub async fn start_run(input: &Value) -> ApiResult<RunSnapshot> {
    let gym = input.get("gymId").and_then(Value::as_str).and_then(gym_by_id);
    let Some(gym) = gym else { return Err(ApiError::bad_request("Choose a Gym to train at.")) };
    let model_id = input.get("modelId").and_then(Value::as_str);
    let Some(model) = model_id.and_then(|id| db().model(id).cloned()) else {
        return Err(ApiError::bad_request("Choose a model to train."));
    };
    let budget = amount(input.get("budget"), MIN_BUDGET, MAX_BUDGET, "a budget")?;
    if gym.status == "soon" {
        return Err(ApiError::new(403, format!("{} is not open yet.", gym.name)));
    }
    // In production the TEE reads the licence from the chain and refuses the call itself.
    if !chain::can_train(gym.exclusive_until.as_deref()) {
        return Err(ApiError::new(
            403,
            format!(
                "{} is under an exclusive window until {}. Only the licence holder can train here.",
                gym.name,
                gym.exclusive_until.as_deref().unwrap_or_default()
            ),
        ));
    }

    // The budget is held out of the vault for the length of the run; what is not spent comes back at settlement.
    let mut run = {
        let mut store = db();
        let Some(m) = store.model_mut(&model.id) else { return Err(ApiError::bad_request("Choose a model to train.")) };
        if m.credits < budget {
            return Err(ApiError::new(
                402,
                format!(
                    "{}'s vault holds ${:.2}, which is less than this ${budget:.2} budget. Add credits or lower the budget.",
                    m.name, m.credits
                ),
            ));
        }
        m.credits = money(m.credits - budget);
        let (hash, vault) = (m.hash.clone(), m.vault.clone());
        let id = format!("run-{}", store.next_run);
        store.next_run += 1;
        RunRecord {
            id,
            gym_id: gym.id.clone(),
            model_id: model.id.clone(),
            budget,
            checkpoint: Some(hash),
            grader_version: Some(gym.grader_version.clone()),
            vault,
            started_at: now_ms(),
            ended_at: None,
            settlement: None,
            evolution: None,
            live: None,
        }
    };
    if is_devnet() && is_live_gym(&gym.id) {
        // Real run: the model's devnet wallet opens a payment channel and pays per rep over x402.
        match start_live_run(&run, gym.price_per_rep).await {
            Ok(vault) => {
                if let Some(m) = db().model_mut(&model.id) {
                    m.vault = vault.clone();
                }
                run.vault = vault;
            }
            Err(err) => {
                if let Some(m) = db().model_mut(&model.id) {
                    m.credits = money(m.credits + budget);
                }
                return Err(ApiError::new(502, format!("Could not start the run on devnet: {err}")));
            }
        }
        run.live = Some(true);
    }
    db().runs.push(run.clone());
    Ok(snapshot(&run, gym))
}

pub async fn settle_run(id: &str) -> ApiResult<RunSnapshot> {
    let (run, gym) = must_get_run(id)?;
    if run.settlement.is_some() {
        return Ok(snapshot(&run, gym));
    }
    let (settlement, ended_at) = if run.live == Some(true) {
        let settlement = settle_live_run(&run).await.map_err(|e| ApiError::new(409, e.to_string()))?;
        (settlement, now_ms())
    } else {
        let ended_at = now_ms();
        let ended = RunRecord { ended_at: Some(ended_at), ..run.clone() };
        let spent = money(snapshot(&ended, gym).spent);
        let tx = chain::settle(&run.vault);
        let settlement = Settlement {
            tx,
            total: spent,
            leader: spent * SPLIT.leader,
            contributors: spent * SPLIT.contributors,
            platform: spent * SPLIT.platform,
        };
        (settlement, ended_at)
    };
    let mut store = db();
    let total = settlement.total;
    let stored = store.run_mut(id).ok_or_else(run_not_found)?;
    stored.ended_at = Some(ended_at);
    stored.settlement = Some(settlement);
    let run = stored.clone();
    if let Some(m) = store.model_mut(&run.model_id) {
        m.credits = money(m.credits + run.budget - total);
    }
    Ok(snapshot(&run, gym))
}

pub async fn run_sealed_test(id: &str) -> ApiResult<RunSnapshot> {
    let (run, gym) = must_get_run(id)?;
    if run.settlement.is_none() {
        return Err(ApiError::new(409, "Settle the run before running the sealed evaluation."));
    }
    if run.evolution.is_some() {
        return Err(ApiError::new(409, "This run has already used its sealed evaluation."));
    }
    let model = get_model(&run.model_id)?;

    if run.live == Some(true) {
        let evo = sealed_test_live_run(&run).await.map_err(|e| ApiError::new(502, e.to_string()))?;
        let mut store = db();
        let stored = store.run_mut(id).ok_or_else(run_not_found)?;
        stored.evolution = Some(evo.clone());
        let run = stored.clone();
        if let Some(m) = store.model_mut(&model.id) {
            let eval = |at: String, score: f64, hash: &str| Eval {
                gym_id: gym.id.clone(),
                at,
                score,
                hash: hash.to_string(),
                attestation_tx: evo.attestation_tx.clone(),
            };
            m.evals.push(eval(iso(run.started_at), evo.before, &evo.from_hash));
            m.evals.push(eval(iso(now_ms()), evo.after, &evo.to_hash));
            m.hash = evo.to_hash.clone();
            if evo.evolved {
                m.stage = "bough".into();
            }
        }
        return Ok(snapshot(&run, gym));
    }

    let snap = snapshot(&run, gym);
    let before = model.evals.iter().rev().find(|e| e.gym_id == gym.id).map_or(BASELINE, |e| e.score);
    // Transfer is measured at a different creator's Gym so no single creator can influence it.
    let transfer_gym = gyms()
        .iter()
        .find(|g| g.id != gym.id && g.category == gym.category && g.status == "open" && g.leader.handle != gym.leader.handle)
        .unwrap_or(gym);
    let progress = if snap.max_reps > 0 { snap.reps as f64 / snap.max_reps as f64 } else { 0.0 };
    let result = sealed_test(&run, progress, before, &transfer_gym.name);
    let to_hash = new_hash(&format!("{}:{}", run.id, model.hash));
    let tx = chain::attest("improvement", None);

    let evolution = Evolution {
        from_hash: model.hash.clone(),
        to_hash: to_hash.clone(),
        before: result.before,
        after: result.after,
        ci: result.ci,
        transfer: result.transfer,
        regression: result.regression,
        attestation_tx: tx.clone(),
        evolved: result.evolved,
    };
    let mut store = db();
    let stored = store.run_mut(id).ok_or_else(run_not_found)?;
    stored.evolution = Some(evolution);
    let run = stored.clone();
    if let Some(m) = store.model_mut(&model.id) {
        // The first sealed test at a Gym also records where the model started from.
        if !m.evals.iter().any(|e| e.gym_id == gym.id) {
            m.evals.push(Eval {
                gym_id: gym.id.clone(),
                at: iso(run.started_at),
                score: before,
                hash: m.hash.clone(),
                attestation_tx: tx.clone(),
            });
        }
        m.evals.push(Eval { gym_id: gym.id.clone(), at: iso(now_ms()), score: result.after, hash: to_hash.clone(), attestation_tx: tx });
        m.hash = to_hash;
        if result.evolved {
            m.stage = "bough".into();
        }
    }
    Ok(snapshot(&run, gym))
}

/* ---------- Rankings ---------- */

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotScore {
    pub gym_id: String,
    pub score: f64,
    pub gym_name: String,
}

/// A bot on the league table. Profiles stored with Atlas sessions carry extra
/// fields (checkpoint, startedAt), which are kept as they are.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedBot {
    pub id: String,
    pub name: String,
    pub trainer: String,
    pub head: String,
    pub scores: Vec<BotScore>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LeagueRow {
    pub trainer: String,
    pub model: String,
    pub gym_name: String,
    pub score: f64,
    pub yours: bool,
}

fn bot_score(gym_id: &str, score: f64) -> BotScore {
    BotScore {
        gym_id: gym_id.to_string(),
        score,
        gym_name: gym_by_id(gym_id).map_or_else(|| gym_id.to_string(), |g| g.name.clone()),
    }
}

/// The rival demo bots, then this server's models with their latest score per Gym.
pub fn ranking_bots() -> Vec<RankedBot> {
    let rivals = RIVAL_BOTS.iter().map(|bot| RankedBot {
        id: bot.id.into(),
        name: bot.name.into(),
        trainer: bot.trainer.into(),
        head: bot.head.into(),
        scores: bot.results.iter().map(|&(id, score)| bot_score(id, score)).collect(),
        extra: Map::new(),
    });
    let models = list_models().into_iter().map(|model| {
        // One score per Gym, in first-seen order, holding the latest value (`new Map(entries)`).
        let mut latest: Vec<&Eval> = Vec::new();
        for e in &model.evals {
            match latest.iter_mut().find(|x| x.gym_id == e.gym_id) {
                Some(slot) => *slot = e,
                None => latest.push(e),
            }
        }
        RankedBot {
            scores: latest.iter().map(|e| bot_score(&e.gym_id, e.score)).collect(),
            id: model.id.clone(),
            name: model.name.clone(),
            trainer: model.trainer.clone(),
            head: bot_for_look(&model.look),
            extra: Map::new(),
        }
    });
    rivals.chain(models).collect()
}

/// Every bot's score at every Gym, best first.
pub fn league(bots: &[RankedBot]) -> Vec<LeagueRow> {
    let mut rows: Vec<LeagueRow> = bots
        .iter()
        .flat_map(|bot| {
            bot.scores.iter().map(move |e| LeagueRow {
                trainer: bot.trainer.clone(),
                model: bot.name.clone(),
                gym_name: e.gym_name.clone(),
                score: e.score,
                yours: bot.trainer == "local",
            })
        })
        .collect();
    rows.sort_by(|a, b| b.score.total_cmp(&a.score));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn league_sorts_best_first_and_marks_local_models() {
        let rows = league(&ranking_bots());
        assert!(rows.windows(2).all(|w| w[0].score >= w[1].score));
        assert_eq!(rows[0].model, "Clover");
        assert_eq!(rows[0].gym_name, gym_by_id("solana-transactions").map_or("solana-transactions".into(), |g| g.name.clone()));
        assert!(rows.iter().any(|r| r.yours && r.model == "Mistral Small 4"));
        // The seeded model's two contract-review results collapse to the latest one.
        assert_eq!(rows.iter().filter(|r| r.model == "Mistral Small 4").count(), 2);
    }

    #[test]
    fn amounts_are_validated_like_typescript() {
        let err = amount(Some(&serde_json::json!("5")), MIN_BUDGET, MAX_BUDGET, "a budget").unwrap_err();
        assert_eq!(err.message, "Set a budget between $10 and $1,000.");
        assert_eq!(amount(Some(&serde_json::json!("12.5")), MIN_BUDGET, MAX_BUDGET, "a budget").unwrap(), 12.5);
        assert_eq!(amount(Some(&serde_json::json!(12.344)), MIN_BUDGET, MAX_BUDGET, "a budget").unwrap(), 12.34);
    }
}
