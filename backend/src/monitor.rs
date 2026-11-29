//! The run monitor (`lib/run-monitor.ts`, `lib/monitor-demo.ts`,
//! `lib/sample-run.ts` and the snapshot built by `GET /api/monitor`).
//!
//! It shows every run a trainer can see: runs they report over telemetry,
//! this server's channel runs (simulated, or real on devnet), Atlas bot
//! sessions, training jobs outside the app read from the grader's tabs, and a
//! one-minute sample walkthrough.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::atlas_registry::{atlas_sessions, find_run_gym_profile, list_atlas_gyms, sqlite_iso};
use crate::catalog::{bot_for_look, gym_by_id};
use crate::chain::SPLIT;
use crate::devnet_runs::live_progress;
use crate::external_runs::external_runs;
use crate::http::ApiResult;
use crate::integration_auth::{identify, viewer_configured, Access};
use crate::js::{self, now_ms, parse_iso, ser_num, ser_opt_num};
use crate::reported_runs::reported_runs;
use crate::service::{list_models, list_runs};
use crate::sim::{reward_at, GROUP_SIZE, SECONDS_TO_SPEND_BUDGET};
use crate::store::Model;
use crate::types::{self, RewardPoint};

/* ---------- Vocabulary (lib/run-monitor.ts) ---------- */

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Vocabulary {
    event_kinds: Vec<String>,
    run_statuses: Vec<String>,
}

fn vocabulary() -> &'static Vocabulary {
    static DATA: OnceLock<Vocabulary> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(include_str!("../data/monitor.json")).expect("data/monitor.json"))
}

/// Every timeline event kind ("opened", "graded", "voucher", ...), keys of `eventLabels`.
pub fn event_kinds() -> &'static [String] {
    &vocabulary().event_kinds
}

/// "Queued", "Training", ..., "Stopped".
pub fn run_statuses() -> &'static [String] {
    &vocabulary().run_statuses
}

pub fn is_active_run(status: &str) -> bool {
    matches!(status, "Queued" | "Training" | "Paused" | "Evaluating")
}

/* ---------- Types ---------- */

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MonitorModel {
    pub id: String,
    pub name: String,
    pub head: String,
    pub trainer: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worker {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trainer: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_num")]
    pub reps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_num")]
    pub latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_at: Option<i64>,
}

/// One step on a run's timeline. Demo timelines use negative `seq` for
/// events added after the fact (flags, settlement, evaluation).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorEvent {
    pub seq: i64,
    pub at: i64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trainer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_num")]
    pub reps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reward: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_num")]
    pub latency_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl From<types::MonitorEvent> for MonitorEvent {
    fn from(e: types::MonitorEvent) -> Self {
        Self {
            seq: e.seq as i64,
            at: e.at,
            kind: e.kind,
            group: e.group,
            trainer: e.trainer,
            worker: e.worker,
            reps: e.reps,
            reward: e.reward,
            amount: e.amount,
            latency_ms: e.latency_ms,
            signature: e.signature,
        }
    }
}

/// How a run's Gym is shown: its map sign or registry entry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunGymProfile {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    pub byline: String,
    pub image: String,
    /// "avatar" | "logo".
    pub portrait: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Evaluation {
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_num")]
    pub before: Option<f64>,
    #[serde(serialize_with = "ser_num")]
    pub after: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorRun {
    pub id: String,
    pub model: MonitorModel,
    pub gym: String,
    pub gym_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gym_profile: Option<RunGymProfile>,
    pub skills: Vec<String>,
    pub started_at: i64,
    /// "Atlas demo" | "Channel demo" | "Devnet" | "Reported" | "Sample run".
    pub source: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grader_version: Option<String>,
    #[serde(serialize_with = "ser_num")]
    pub reps: f64,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_num")]
    pub target: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<f64>,
    pub history: Vec<RewardPoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score_history: Option<Vec<RewardPoint>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollout_scores: Option<Vec<RewardPoint>>,
    pub workers: Vec<Worker>,
    pub events: Vec<MonitorEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "ser_opt_num")]
    pub step: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<Evaluation>,
    /// `{leader, contributors, platform}`; channel demo runs pass their whole settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<Value>,
    /// "settle" | "test" | "evaluate".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Payment channel of a devnet run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Fields a reported run carries beyond these (`revision`, `shareGradingVolume`).
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A run in the monitor's list.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRow {
    pub id: String,
    pub source: String,
    pub model: MonitorModel,
    pub gym: String,
    pub skills: Vec<String>,
    pub status: String,
    pub started_at: i64,
    #[serde(serialize_with = "ser_num")]
    pub reps: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepted: Option<f64>,
    pub worker_count: usize,
    pub active_workers: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorSnapshot {
    pub at: i64,
    pub trainer: String,
    pub can_connect: bool,
    pub connected: bool,
    pub models: Vec<MonitorModel>,
    pub runs: Vec<RunRow>,
    pub detail: Option<MonitorRun>,
}

/* ---------- Demo runs (lib/monitor-demo.ts) ---------- */

pub fn monitor_model(model: &Model) -> MonitorModel {
    MonitorModel { id: model.id.clone(), name: model.name.clone(), trainer: model.trainer.clone(), head: bot_for_look(&model.look) }
}

fn event(seq: i64, at: i64, kind: &str) -> MonitorEvent {
    MonitorEvent { seq, at, kind: kind.into(), ..Default::default() }
}

/// Demo groups use the same clock and batch size as their source session. Only the latest groups are animated.
fn demo_groups(run: &mut MonitorRun, size: f64, duration: f64) {
    let target = run.target.unwrap_or(0.0);
    let groups = (run.reps / size).floor() as i64;
    let worker = "demo-worker";
    run.workers.push(Worker {
        id: worker.into(),
        state: if run.status == "Training" { "Generating" } else { "Finished" }.into(),
        checkpoint: run.checkpoint.clone(),
        reps: Some(run.reps),
        ..Default::default()
    });
    run.events.push(event(0, run.started_at, "opened"));
    for n in (groups - 15).max(1)..=groups {
        let nf = n as f64;
        let at = run.started_at + ((duration * size * nf) / target).ceil() as i64;
        let step = 120f64.min((duration * size) / target / 3.0);
        let group = Some(format!("batch-{n}"));
        let w = Some(worker.to_string());
        run.events.push(MonitorEvent { group: group.clone(), worker: w.clone(), ..event(n * 4 - 2, js::round(at as f64 - 2.0 * step) as i64, "dispatched") });
        run.events.push(MonitorEvent { group: group.clone(), worker: w.clone(), ..event(n * 4 - 1, js::round(at as f64 - step) as i64, "submitted") });
        run.events.push(MonitorEvent {
            group,
            worker: w,
            reps: Some(size),
            reward: (run.source == "Channel demo").then(|| reward_at(&run.id, (nf * size) / target)),
            ..event(n * 4, at, "graded")
        });
    }
}

fn channel_runs(models: &[MonitorModel]) -> Vec<MonitorRun> {
    let duration = SECONDS_TO_SPEND_BUDGET * 1000.0;
    list_runs()
        .into_iter()
        .filter_map(|s| {
            let model = models.iter().find(|m| m.id == s.run.model_id)?.clone();
            let gym = gym_by_id(&s.run.gym_id)?;
            let r = &s.run;
            let mut run = MonitorRun {
                id: r.id.clone(),
                model,
                gym: gym.name.clone(),
                gym_id: gym.id.clone(),
                skills: vec![gym.task_type.clone()],
                source: "Channel demo".into(),
                started_at: r.started_at,
                status: match (&r.settlement, &r.evolution) {
                    (Some(_), Some(_)) => "Completed",
                    (Some(_), None) => "Ready to evaluate",
                    (None, _) if s.status == "training" => "Training",
                    (None, _) => "Ready to settle",
                }
                .into(),
                reps: s.reps as f64,
                target: Some(s.max_reps as f64),
                budget: Some(r.budget),
                accepted: Some(s.spent),
                reserved: Some(0.0),
                settled: Some(r.settlement.as_ref().map_or(0.0, |x| x.total)),
                split: r.settlement.as_ref().and_then(|x| serde_json::to_value(x).ok()),
                checkpoint: r.checkpoint.clone().or_else(|| r.evolution.as_ref().map(|e| e.from_hash.clone())),
                grader_version: r.grader_version.clone(),
                history: if s.reps > 0 { s.history.clone() } else { vec![] },
                action: match (&r.settlement, &r.evolution) {
                    (None, _) => Some("settle".into()),
                    (Some(_), None) => Some("test".into()),
                    _ => None,
                },
                ..Default::default()
            };
            let live = if r.live == Some(true) { live_progress(&r.id) } else { None };
            if let Some(live) = live {
                // A real devnet run: every event below happened, and Solana events carry their transaction signature.
                run.source = "Devnet".into();
                run.score_history = Some(run.history.iter().filter(|p| p.reps > 0.0).cloned().collect());
                run.rollout_scores = Some(live.rollout_scores);
                run.attestation = Some("Off-chain authority reported".into());
                run.grader_version = live.grader_version.or(run.grader_version);
                run.workers = vec![Worker {
                    id: "devnet-trainer".into(),
                    state: if live.done { "Finished" } else { "Grading" }.into(),
                    reps: Some(live.reps as f64),
                    ..Default::default()
                }];
                run.events = live.timeline.into_iter().map(MonitorEvent::from).collect();
                run.channel = live.channel;
                if let Some(e) = &r.evolution {
                    run.evaluation = Some(Evaluation {
                        before: Some(e.before),
                        after: e.after,
                        transfer: Some("Not measured on devnet yet".into()),
                        regression: Some("Not measured on devnet yet".into()),
                    });
                }
                return Some(run);
            }
            demo_groups(&mut run, GROUP_SIZE as f64, duration);
            let max_reps = if s.max_reps > 0 { s.max_reps as f64 } else { 1.0 };
            for (i, e) in s.events.iter().enumerate() {
                run.events.push(MonitorEvent {
                    group: Some(format!("batch-{}", js::num_str((e.at_rep as f64 / GROUP_SIZE as f64).max(1.0)))),
                    reps: Some(1.0),
                    ..event(-(i as i64 + 1), r.started_at + js::round((duration * e.at_rep as f64) / max_reps) as i64, "flagged")
                });
            }
            if let (Some(ended), Some(settlement)) = (r.ended_at, &r.settlement) {
                run.events.push(MonitorEvent { amount: Some(settlement.total), ..event(-3, ended, "settled") });
            }
            if let Some(e) = &r.evolution {
                run.evaluation = Some(Evaluation {
                    before: Some(e.before),
                    after: e.after,
                    transfer: Some(format!(
                        "{} · {}% to {}%",
                        e.transfer.gym_name,
                        js::num_str(e.transfer.before),
                        js::num_str(e.transfer.after)
                    )),
                    regression: Some(format!("{}% to {}%", js::num_str(e.regression.before), js::num_str(e.regression.after))),
                });
            }
            run.events.sort_by_key(|e| e.at);
            Some(run)
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionProfile {
    id: String,
    name: String,
    head: String,
    trainer: String,
    #[serde(default)]
    checkpoint: Option<String>,
    #[serde(default)]
    started_at: Option<i64>,
}

fn atlas_runs() -> ApiResult<Vec<MonitorRun>> {
    let gyms = list_atlas_gyms()?;
    let mut runs = Vec::new();
    for row in atlas_sessions()? {
        let Some(gym) = gyms.iter().find(|g| g.id == row.gym) else { continue };
        let Ok(profile) = serde_json::from_str::<SessionProfile>(&row.profile) else { continue };
        let request: Value = serde_json::from_str(&row.request).unwrap_or_default();
        let skills: Vec<String> =
            request[1].as_array().map(|s| s.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
        let size = request[4].as_f64().unwrap_or(0.0);
        let ready_at = row.ready_at;
        let start = profile.started_at.unwrap_or(ready_at - 2400);
        let target = row.reps as f64;
        let now = now_ms();
        let done = now >= ready_at;
        let reps = if done {
            target
        } else {
            size * (((target / size) * (now - start).max(0) as f64) / (ready_at - start) as f64).floor()
        };
        let evaluated = row.score.is_some();
        let budget = row.amount_cents as f64 / 100.0;
        let needs_evaluation = gym.held_out != 0 && !evaluated;
        let mut run = MonitorRun {
            id: format!("atlas-{}", row.session),
            session: Some(row.session.clone()),
            source: "Atlas demo".into(),
            model: MonitorModel { id: profile.id, name: profile.name, head: profile.head, trainer: profile.trainer },
            checkpoint: profile.checkpoint,
            gym_id: gym.id.clone(),
            gym: gym.name.clone(),
            skills: skills
                .iter()
                .map(|id| gym.skills.iter().find(|s| s.id == *id).map_or_else(|| id.replace('-', " "), |s| s.name.clone()))
                .collect(),
            started_at: start,
            status: if !done {
                "Training"
            } else if needs_evaluation {
                "Ready to evaluate"
            } else {
                "Completed"
            }
            .into(),
            reps,
            target: Some(target),
            budget: Some(budget),
            accepted: Some((reps * budget) / target),
            action: (done && needs_evaluation).then(|| "evaluate".into()),
            evaluation: row.score.map(|after| Evaluation { after, ..Default::default() }),
            ..Default::default()
        };
        demo_groups(&mut run, size, (ready_at - start) as f64);
        if done {
            run.events.push(event(-1, ready_at, "completed"));
        }
        if let Some(issued) = &row.issued_at {
            let at = parse_iso(&sqlite_iso(issued)).unwrap_or(i64::MIN).max(ready_at);
            run.events.push(event(-2, at, "evaluated"));
        }
        runs.push(run);
    }
    Ok(runs)
}

/// Every run the demo monitor knows about: external jobs, this server's channel runs, then Atlas sessions.
pub fn demo_runs() -> ApiResult<Vec<MonitorRun>> {
    let models: Vec<MonitorModel> = list_models().iter().map(monitor_model).collect();
    let channel = channel_runs(&models);
    let atlas = atlas_runs()?;
    // Real training jobs outside the app (Modal), read from the sealed grader's tabs.
    let external = external_runs(&models, |id| gym_by_id(id).map_or_else(|| id.to_string(), |g| g.name.clone()));
    Ok(external.into_iter().chain(channel).chain(atlas).collect())
}

/* ---------- The sample run (lib/sample-run.ts) ---------- */

/// A read-only, one-minute walkthrough. Its clock and balances are independent of trainer accounts.
pub fn sample_run(origin: i64, now: i64) -> MonitorRun {
    let elapsed = (now - origin).max(0) % 60_000;
    let started_at = now - elapsed;
    let workers = ["worker-01", "worker-02", "worker-03"];
    let operators = ["mira", "rowan", "mira"];
    let mut events: Vec<MonitorEvent> = Vec::new();
    let mut emit = |t: i64, e: MonitorEvent| {
        if t <= elapsed {
            let seq = events.len() as i64;
            events.push(MonitorEvent { at: started_at + t, seq, ..e });
        }
    };
    let e = |kind: &str| event(0, 0, kind);
    emit(0, MonitorEvent { trainer: Some(operators[0].into()), ..e("opened") });
    emit(100, e("registered"));
    emit(250, MonitorEvent { amount: Some(10.0), ..e("funded") });
    let mut history = Vec::new();
    let mut rollout_scores = Vec::new();
    let mut counts = [0u64; 3];
    let mut states = ["Waiting"; 3];
    let checkpoint = "demo-policy-12";
    for batch in 1..=12i64 {
        let begin = 400 + (batch - 1) * 3700;
        let index = ((batch - 1) % 3) as usize;
        let group = Some(format!("reconciliation-{batch:03}"));
        let worker = Some(workers[index].to_string());
        // Each mock rollout earns a score on a sixteen-check rubric. Grading and the chart share these scores.
        let scores: Vec<RewardPoint> = (0..16)
            .map(|i| {
                let reps = ((batch - 1) * 16 + i + 1) as f64;
                let fraction = 0.4 + batch as f64 * 0.029 + 0.2 * (reps * 2.17).sin() + 0.13 * (reps * 0.73).cos();
                RewardPoint { reps, reward: js::round(fraction.clamp(0.0, 1.0) * 16.0) / 16.0 }
            })
            .collect();
        let reward = scores.iter().map(|p| p.reward).sum::<f64>() / scores.len() as f64;
        emit(begin, MonitorEvent { group: group.clone(), worker: worker.clone(), ..e("dispatched") });
        emit(begin + 1600, MonitorEvent { group: group.clone(), worker: worker.clone(), ..e("submitted") });
        emit(begin + 2600, MonitorEvent { group: group.clone(), amount: Some(batch as f64 * 0.8), ..e("voucher") });
        emit(
            begin + 2600,
            MonitorEvent { group: group.clone(), worker: worker.clone(), reps: Some(16.0), reward: Some(reward), latency_ms: Some(1000.0), ..e("graded") },
        );
        emit(begin + 3100, MonitorEvent { group, worker, ..e("optimized") });
        if elapsed >= begin && elapsed < begin + 2600 {
            states[index] = if elapsed < begin + 1600 { "Generating" } else { "Grading" };
        }
        if elapsed >= begin + 2600 {
            rollout_scores.extend(scores);
            history.push(RewardPoint { reps: (batch * 16) as f64, reward });
            counts[index] += 16;
        }
    }
    emit(45_000, MonitorEvent { trainer: Some(operators[0].into()), ..e("checkpoint") });
    emit(47_000, MonitorEvent { amount: Some(9.6), ..e("settled") });
    emit(52_000, e("evaluated"));
    emit(53_000, e("attested"));
    let reps = counts.iter().sum::<u64>() as f64;
    let settled = elapsed >= 47_000;
    MonitorRun {
        id: "sample".into(),
        source: "Sample run".into(),
        started_at,
        gym_id: "accounting".into(),
        gym: "Accounting Gym".into(),
        skills: vec!["Reconciliation".into()],
        model: MonitorModel { id: "sample-qwen".into(), name: "Qwen3.8-27B".into(), head: "relay".into(), trainer: operators[0].into() },
        status: if elapsed < 45_000 {
            "Training"
        } else if elapsed < 52_000 {
            "Evaluating"
        } else {
            "Completed"
        }
        .into(),
        checkpoint: Some(checkpoint.into()),
        grader_version: Some("demo-grader-v1.0".into()),
        step: Some(events.iter().filter(|e| e.kind == "optimized").count() as f64),
        reps,
        target: Some(192.0),
        budget: Some(10.0),
        accepted: Some(reps * 0.05),
        reserved: Some(if states.contains(&"Grading") { 0.8 } else { 0.0 }),
        settled: Some(if settled { 9.6 } else { 0.0 }),
        split: settled.then(|| {
            json!({ "leader": 9.6 * SPLIT.leader, "contributors": 9.6 * SPLIT.contributors, "platform": 9.6 * SPLIT.platform })
        }),
        workers: workers
            .iter()
            .enumerate()
            .map(|(i, id)| Worker {
                id: (*id).into(),
                trainer: Some(operators[i].into()),
                heartbeat_at: Some(started_at + (elapsed.min(45_000) / 2000) * 2000),
                state: if elapsed >= 45_000 { "Finished" } else { states[i] }.into(),
                checkpoint: Some(checkpoint.into()),
                reps: Some(counts[i] as f64),
                ..Default::default()
            })
            .collect(),
        history,
        rollout_scores: Some(rollout_scores),
        events,
        attestation: Some("Sample only".into()),
        evaluation: (elapsed >= 52_000).then(|| Evaluation { before: Some(43.0), after: 64.0, ..Default::default() }),
        ..Default::default()
    }
}

/* ---------- The snapshot (GET /api/monitor) ---------- */

/// What one monitor request asks for.
pub struct MonitorQuery {
    /// `?run=`: a run id, "sample" or "current".
    pub selected: Option<String>,
    pub sample_start: i64,
    /// `?trainer=`, used when no viewer key is connected.
    pub trainer: Option<String>,
    /// The `monitor_view` cookie.
    pub key: Option<String>,
}

impl MonitorQuery {
    /// `sampleStart` must be a past Unix millisecond time; otherwise the sample started 12 seconds ago.
    pub fn sample_start(requested: Option<&str>) -> i64 {
        let n = requested.map_or(0.0, js::parse_number);
        let now = now_ms();
        if js::is_safe_integer(n) && n > 0.0 && n <= now as f64 {
            n as i64
        } else {
            now - 12_000
        }
    }
}

/// Builds one snapshot. `last_active` carries the most recent active run across a stream's snapshots.
pub fn snapshot(q: &MonitorQuery, last_active: &mut Option<String>) -> ApiResult<MonitorSnapshot> {
    let viewer = identify(q.key.as_deref(), Access::ViewerKey);
    let trainer = viewer.clone().or_else(|| q.trainer.clone()).unwrap_or_else(|| "local".into());
    let demo = demo_runs()?;
    let real = match &viewer {
        Some(v) => reported_runs(v)?,
        None => vec![],
    };
    let mut all: Vec<MonitorRun> = real.into_iter().chain(demo.iter().filter(|r| r.model.trainer == trainer).cloned()).collect();
    all.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    let active = all.iter().find(|r| is_active_run(&r.status));
    if let Some(a) = active {
        *last_active = Some(a.id.clone());
    }
    let detail = match q.selected.as_deref() {
        Some("sample") => Some(sample_run(q.sample_start, now_ms())),
        Some("current") => active.or_else(|| all.iter().find(|r| Some(&r.id) == last_active.as_ref())).cloned(),
        Some(id) => all.iter().find(|r| r.id == id).or_else(|| demo.iter().find(|r| r.id == id)).cloned(),
        None => None,
    };
    let mut models: Vec<MonitorModel> = list_models().iter().map(monitor_model).filter(|m| m.trainer == trainer).collect();
    for r in &all {
        match models.iter_mut().find(|m| m.id == r.model.id) {
            Some(slot) => *slot = r.model.clone(),
            None => models.push(r.model.clone()),
        }
    }
    let detail = match detail {
        Some(mut d) => {
            d.gym_profile = find_run_gym_profile(&d.gym_id)?;
            Some(d)
        }
        None => None,
    };
    Ok(MonitorSnapshot {
        at: now_ms(),
        trainer,
        can_connect: viewer_configured(),
        connected: viewer.is_some(),
        models,
        runs: all
            .iter()
            .map(|r| RunRow {
                id: r.id.clone(),
                source: r.source.clone(),
                model: r.model.clone(),
                gym: r.gym.clone(),
                skills: r.skills.clone(),
                status: r.status.clone(),
                started_at: r.started_at,
                reps: r.reps,
                budget: r.budget,
                accepted: r.accepted,
                worker_count: r.workers.len(),
                active_workers: r.workers.iter().filter(|w| w.state != "Offline" && w.state != "Finished").count(),
            })
            .collect(),
        detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_run_progresses_over_its_minute() {
        let start = sample_run(0, 1_000);
        assert_eq!(start.status, "Training");
        assert_eq!(start.reps, 0.0);
        let mid = sample_run(0, 20_000);
        assert!(mid.reps > 0.0 && mid.history.len() as f64 * 16.0 == mid.reps);
        let end = sample_run(0, 59_000);
        assert_eq!(end.status, "Completed");
        assert_eq!(end.reps, 192.0);
        assert!(end.evaluation.is_some() && end.split.is_some());
        assert!(end.events.windows(2).all(|w| w[0].seq + 1 == w[1].seq));
    }
}
