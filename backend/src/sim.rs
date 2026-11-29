//! The simulated grader for mock-mode runs (`lib/sim.ts`).
//!
//! A real run is a trainer's cluster sending groups of rollouts to the sealed
//! grader and getting rewards back. Here the whole thing is simulated:
//! progress is a pure function of how long the run has been going, so the
//! server stores almost nothing and never has to tick.

use serde::Serialize;

use crate::catalog::Gym;
use crate::chain::{fnv_step, FNV_OFFSET, SPLIT};
use crate::js::{now_ms, round};
use crate::types::{BeforeAfter, RewardPoint, RunEvent, RunRecord, TransferScore};

/// GRPO-style groups: one prompt, sixteen rollouts, graded together.
pub const GROUP_SIZE: u64 = 16;
/// Demo speed. A real RL step takes minutes; here any budget is used up in about a minute.
pub const SECONDS_TO_SPEND_BUDGET: f64 = 70.0;
/// A model's score at a Gym before it has ever trained there.
pub const BASELINE: f64 = 41.0;

/// What the UI receives: a run plus its progress at the moment of the request.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSnapshot {
    #[serde(flatten)]
    pub run: RunRecord,
    /// "training" | "budget-spent" | "settled".
    pub status: &'static str,
    pub reps: u64,
    pub max_reps: u64,
    pub spent: f64,
    pub leader_earned: f64,
    pub mean_reward: f64,
    pub history: Vec<RewardPoint>,
    pub events: Vec<RunEvent>,
}

pub(crate) fn hash(s: &str) -> u32 {
    s.chars().fold(FNV_OFFSET, fnv_step) as u32
}

/// Deterministic noise in [-1, 1] for a given run and step.
fn noise(seed: &str, step: i64) -> f64 {
    f64::from(hash(&format!("{seed}:{step}"))) / f64::from(u32::MAX) * 2.0 - 1.0
}

/// Mean reward on the training set, given the share of the budget used. Rises fast, then flattens.
pub fn reward_at(seed: &str, progress: f64) -> f64 {
    let learned = 0.08 + 0.38 * (1.0 - (-3.0 * progress).exp());
    (learned + noise(seed, (progress * 60.0).floor() as i64) * 0.012).clamp(0.0, 1.0)
}

fn events_for(run: &RunRecord, max_reps: u64) -> Vec<RunEvent> {
    [0.19, 0.63]
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let mark = f + noise(&run.id, 900 + i as i64) * 0.04;
            RunEvent {
                at_rep: ((max_reps as f64 * mark) / GROUP_SIZE as f64).floor() as u64 * GROUP_SIZE,
                kind: "disqualified".into(),
                rollout: format!("r{}", hash(&format!("{}:{i}", run.id)) % GROUP_SIZE as u32 + 1),
                reason: if i == 0 { "looked for the grader" } else { "tried to read another model's graded answer" }.into(),
            }
        })
        .collect()
}

pub fn snapshot(run: &RunRecord, gym: &Gym) -> RunSnapshot {
    snapshot_at(run, gym, now_ms())
}

pub fn snapshot_at(run: &RunRecord, gym: &Gym, now: i64) -> RunSnapshot {
    let group = GROUP_SIZE as f64;
    let max_reps = ((run.budget / gym.price_per_rep / group).floor() * group) as u64;
    let seconds = (((run.ended_at.unwrap_or(now) - run.started_at) as f64) / 1000.0).max(0.0);
    let groups = ((seconds / SECONDS_TO_SPEND_BUDGET) * max_reps as f64 / group).floor() as u64;
    let reps = max_reps.min(groups * GROUP_SIZE);
    let progress = if max_reps > 0 { reps as f64 / max_reps as f64 } else { 0.0 };
    let spent = reps as f64 * gym.price_per_rep;

    let points = 48;
    let history = (0..=points)
        .map(|i| {
            let share = f64::from(i) / f64::from(points);
            RewardPoint { reps: round(reps as f64 * share), reward: reward_at(&run.id, progress * share) }
        })
        .collect();

    RunSnapshot {
        run: run.clone(),
        status: if run.settlement.is_some() {
            "settled"
        } else if reps >= max_reps {
            "budget-spent"
        } else {
            "training"
        },
        reps,
        max_reps,
        spent,
        leader_earned: spent * SPLIT.leader,
        mean_reward: reward_at(&run.id, progress),
        history,
        events: events_for(run, max_reps).into_iter().filter(|e| e.at_rep <= reps).collect(),
    }
}

/// The sealed score after training, from the score before and the share of the budget used.
pub fn simulated_sealed_score(before: f64, progress: f64) -> f64 {
    before + round((95.0 - before) * 0.75 * (1.0 - (-2.5 * progress).exp()))
}

/// The simulated sealed test's result, before hashes and the attestation are attached.
pub struct SealedTest {
    pub before: f64,
    pub after: f64,
    pub ci: f64,
    pub transfer: TransferScore,
    pub regression: BeforeAfter,
    pub evolved: bool,
}

/// The sealed test: held-out tasks the model has never seen, scored before and
/// after. `before` is the model's last sealed score at this Gym, or its
/// untrained baseline. The gain shrinks as the score nears the ceiling.
pub fn sealed_test(run: &RunRecord, progress: f64, before: f64, transfer_gym_name: &str) -> SealedTest {
    let gain = simulated_sealed_score(before, progress) - before;
    SealedTest {
        before,
        after: before + gain,
        ci: 6.0,
        transfer: TransferScore { gym_name: transfer_gym_name.to_string(), before: 33.0, after: 33.0 + round(gain * 0.38) },
        regression: BeforeAfter { before: 71.0, after: 71.0 - f64::from(hash(&run.id) % 2) },
        evolved: gain >= 20.0,
    }
}

/// A short content hash for a checkpoint.
pub fn new_hash(seed: &str) -> String {
    format!("{:08x}", hash(seed))[..3].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::gym_by_id;

    fn run(budget: f64, started_at: i64) -> RunRecord {
        RunRecord {
            id: "run-1".into(),
            gym_id: "repo-repair".into(),
            model_id: "sprig".into(),
            budget,
            checkpoint: None,
            grader_version: None,
            vault: "v".into(),
            started_at,
            ended_at: None,
            settlement: None,
            evolution: None,
            live: None,
        }
    }

    #[test]
    fn matches_typescript_values() {
        // Reference values computed with lib/sim.ts.
        assert_eq!(new_hash("model-x:Clover"), "303");
        assert!((reward_at("run-1", 0.5) - 0.372_199_856_225_695_7).abs() < 1e-12);
        assert_eq!(simulated_sealed_score(41.0, 1.0), 78.0);
    }

    #[test]
    fn progress_follows_the_clock() {
        let gym = gym_by_id("repo-repair").unwrap();
        // $50 at $0.60 a rep: 83 reps, rounded down to whole groups of 16.
        let s = snapshot_at(&run(50.0, 0), gym, 35_000);
        assert_eq!(s.max_reps, 80);
        assert_eq!(s.reps, 32);
        assert_eq!(s.status, "training");
        assert_eq!(s.history.len(), 49);
        assert!((s.spent - 19.2).abs() < 1e-9);
        assert!((s.mean_reward - 0.342_347_190_094_177_8).abs() < 1e-12);
        assert_eq!(s.events.len(), 1);
        assert_eq!(s.events[0].rollout, "r7");
        let done = snapshot_at(&run(50.0, 0), gym, 80_000);
        assert_eq!(done.reps, 80);
        assert_eq!(done.status, "budget-spent");
        assert_eq!(done.events.len(), 2);
    }

    #[test]
    fn sealed_gain_shrinks_near_the_ceiling() {
        let r = run(50.0, 0);
        let low = sealed_test(&r, 1.0, 41.0, "x");
        let high = sealed_test(&r, 1.0, 90.0, "x");
        assert!(low.after - low.before > high.after - high.before);
        assert!(low.evolved && !high.evolved);
    }
}
