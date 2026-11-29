//! The app's static catalogues: the Gym catalogue (`lib/gyms.ts`), the realm
//! atlas (`lib/realms.ts`), bot looks (`lib/looks.ts`), creator portraits
//! (`lib/creator-profiles.ts`), benchmark credits (`lib/benchmarks.ts`) and
//! base models (`lib/model-catalog.ts`).
//!
//! The tables themselves are exported from the frontend modules into
//! `backend/data/*.json` by `web/scripts/export-backend-data.ts` and embedded
//! here; only the logic is ported.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/* ---------- The Gym catalogue (lib/gyms.ts) ---------- */

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Category {
    pub id: String,
    pub name: String,
    pub about: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grading {
    pub method: String,
    pub detail: String,
    /// True when an LLM judge is part of the grader, which needs extra validation.
    pub uses_judge: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Leader {
    pub handle: String,
    pub sprite: String,
}

/// A Gym in the catalogue. In production this is read from the onchain Gym registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gym {
    pub id: String,
    pub name: String,
    pub category: String,
    /// Short label for the kind of work, e.g. "Code repair".
    pub task_type: String,
    /// One sentence: what a model gets better at by training here.
    pub purpose: String,
    /// Three example task prompts. Prompts are public; answers and tests are not.
    pub sample_tasks: Vec<String>,
    pub grading: Grading,
    /// What the model works with inside its own sandbox.
    pub tools: Vec<String>,
    /// How long one attempt is.
    pub horizon: String,
    /// Who gets a return from training here.
    pub best_for: String,
    /// The industry practice this Gym mirrors.
    pub grounded_in: String,
    /// Why current frontier models fail here: the capability gap the Gym measures.
    pub why_hard: String,
    /// Shown on the card and used by the tag filter. Short, shared across Gyms.
    pub tags: Vec<String>,
    /// Extra words people might search for. Never shown.
    pub keywords: Vec<String>,
    pub leader: Leader,
    pub tier: u8,
    /// Pass-rate band of reference models, in percent.
    pub pass_band: [f64; 2],
    pub price_per_rep: f64,
    pub train_tasks: u64,
    pub held_out_tasks: u64,
    pub status: String,
    /// ISO date; only set while a lab holds an exclusive window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusive_until: Option<String>,
    /// Aggregated, opt-in results from trainers. Null until anyone has trained here.
    pub report: Option<Value>,
    pub roof: String,
    pub grader_version: String,
    pub code_hash: String,
    pub checks: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GymData {
    categories: Vec<Category>,
    gyms: Vec<Gym>,
    all_tags: Vec<String>,
    grading_methods: Vec<String>,
}

fn gym_data() -> &'static GymData {
    static DATA: OnceLock<GymData> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(include_str!("../data/gyms.json")).expect("data/gyms.json"))
}

pub fn gyms() -> &'static [Gym] {
    &gym_data().gyms
}

pub fn gym_by_id(id: &str) -> Option<&'static Gym> {
    gyms().iter().find(|g| g.id == id)
}

pub fn categories() -> &'static [Category] {
    &gym_data().categories
}

pub fn category_by_id(id: Option<&str>) -> Option<&'static Category> {
    categories().iter().find(|c| Some(c.id.as_str()) == id)
}

/// Every tag in use, most common first, for the tag filter.
pub fn all_tags() -> &'static [String] {
    &gym_data().all_tags
}

/// How a Gym decides a rollout's reward. These are the methods vendors actually use.
pub fn grading_methods() -> &'static [String] {
    &gym_data().grading_methods
}

/* ---------- The realm atlas (lib/realms.ts) ---------- */

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GymCreator {
    pub handle: String,
    pub avatar: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicSample {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub prop: String,
    pub training: Vec<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_samples: Option<Vec<PublicSample>>,
}

/// A Gym on the realm atlas: a built-in catalogue entry or one a creator published.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealmGym {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creator: Option<GymCreator>,
    pub id: String,
    pub realm: String,
    pub name: String,
    pub description: String,
    pub cents: i64,
    pub development: i64,
    pub held_out: i64,
    pub skills: Vec<Skill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Realm {
    pub id: String,
    pub name: String,
    #[serde(flatten)]
    pub rest: serde_json::Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RealmData {
    realms: Vec<Realm>,
    realm_gyms: Vec<RealmGym>,
    station_props: Vec<String>,
    bands: Vec<String>,
    benchmarks: BTreeMap<String, Value>,
    developers: BTreeMap<String, GymCreator>,
}

fn realm_data() -> &'static RealmData {
    static DATA: OnceLock<RealmData> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(include_str!("../data/realms.json")).expect("data/realms.json"))
}

pub fn realms() -> &'static [Realm] {
    &realm_data().realms
}

pub fn realm_gyms() -> &'static [RealmGym] {
    &realm_data().realm_gyms
}

/// Station furnishings a creator may put in a training class's room.
pub fn station_props() -> &'static [String] {
    &realm_data().station_props
}

/// Difficulty bands: "Beginner", "Intermediate", "Advanced". "Adaptive" mixes them.
pub fn bands() -> &'static [String] {
    &realm_data().bands
}

pub fn is_difficulty(d: &str) -> bool {
    d == "Adaptive" || bands().iter().any(|b| b == d)
}

pub fn skill_count(skill: &Skill) -> i64 {
    skill.training.iter().sum::<i64>() + skill.records.as_ref().map_or(0, |r| r.len() as i64)
}

/// Tasks of a class available at this difficulty.
pub fn eligible(skill: &Skill, difficulty: &str) -> i64 {
    if difficulty == "Adaptive" {
        return skill_count(skill);
    }
    let band = bands().iter().position(|b| b == difficulty);
    band.and_then(|i| skill.training.get(i).copied()).unwrap_or(0)
}

/// Only published examples for classes with authorized training tasks are available to bots.
pub fn training_examples(gym: &RealmGym) -> Vec<Value> {
    let mut out = Vec::new();
    for s in gym.skills.iter().filter(|s| skill_count(s) > 0) {
        let samples: Vec<Value> = match &s.records {
            Some(records) => records.clone(),
            None => {
                let first = PublicSample { prompt: s.example.clone().unwrap_or_default(), input: s.sample_input.clone() };
                std::iter::once(first)
                    .chain(s.additional_samples.clone().unwrap_or_default())
                    .enumerate()
                    .map(|(i, sample)| {
                        let mut v = serde_json::to_value(sample).unwrap_or_default();
                        let id = if i == 0 { format!("{}.example", s.id) } else { format!("{}.example-{}", s.id, i + 1) };
                        v["id"] = json!(id);
                        v
                    })
                    .collect()
            }
        };
        for mut sample in samples {
            if sample["prompt"].as_str().unwrap_or("").trim().is_empty() {
                continue;
            }
            sample["classId"] = json!(s.id);
            sample["className"] = json!(s.name);
            out.push(sample);
        }
    }
    out
}

/* ---------- Creators and benchmarks (lib/creator-profiles.ts, lib/benchmarks.ts) ---------- */

/// Fictional independent creators for the sample catalog, keyed by Gym id.
pub fn developers() -> &'static BTreeMap<String, GymCreator> {
    &realm_data().developers
}

/// A stable portrait for a handle that never picked one.
pub fn default_portrait(handle: &str) -> &'static str {
    let id = handle.trim().to_lowercase();
    if id == "local" {
        return "scout";
    }
    let mut hash: u32 = 0;
    for c in id.chars() {
        let unit = c.encode_utf16(&mut [0; 2])[0];
        hash = hash.wrapping_mul(31).wrapping_add(u32::from(unit));
    }
    let t = trainers();
    &t[hash as usize % t.len()]
}

/// The published benchmark a built-in Gym credits, if any.
pub fn benchmark_for(gym_id: &str) -> Option<&'static Value> {
    realm_data().benchmarks.get(gym_id)
}

/// What a Gym's map sign shows: its creator, or the benchmark provider it credits.
pub struct GymSign {
    pub creator: Option<GymCreator>,
    pub name: String,
    pub title: String,
    pub image: String,
    pub reference: Option<&'static Value>,
}

pub fn gym_sign(gym: &RealmGym) -> GymSign {
    let reference = benchmark_for(&gym.id);
    let creator = gym.creator.clone().or_else(|| developers().get(&gym.id).cloned()).or_else(|| {
        reference.is_none().then(|| GymCreator { handle: "local".into(), avatar: "scout".into() })
    });
    let provider = reference.map(|r| &r["provider"]);
    GymSign {
        name: match &creator {
            Some(c) => format!("@{}", c.handle),
            None => provider.and_then(|p| p["name"].as_str()).unwrap_or_default().to_string(),
        },
        title: reference.and_then(|r| r["name"].as_str()).unwrap_or(&gym.name).to_string(),
        image: match &creator {
            Some(c) => format!("/trainers/{}.png", c.avatar),
            None => provider.and_then(|p| p["logo"].as_str()).unwrap_or_default().to_string(),
        },
        creator,
        reference,
    }
}

/* ---------- Looks (lib/looks.ts) and base models (lib/model-catalog.ts) ---------- */

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LookData {
    bot_heads: Vec<String>,
    trainers: Vec<String>,
    legacy_palette: BTreeMap<String, Vec<String>>,
    model_catalog: BTreeMap<String, Value>,
}

fn look_data() -> &'static LookData {
    static DATA: OnceLock<LookData> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(include_str!("../data/looks.json")).expect("data/looks.json"))
}

pub fn bot_heads() -> &'static [String] {
    &look_data().bot_heads
}

/// Trainer portraits ("scout", "tinker", ...).
pub fn trainers() -> &'static [String] {
    &look_data().trainers
}

pub fn is_trainer_sprite(v: Option<&Value>) -> Option<&'static str> {
    let v = v?.as_str()?;
    trainers().iter().find(|t| *t == v).map(String::as_str)
}

/// A bot head (`{bot}`), or an older checkpoint's palette and headpiece.
pub fn is_pet_look(v: Option<&Value>) -> bool {
    let Some(Value::Object(l)) = v else { return false };
    if let Some(bot) = l.get("bot") {
        return bot.as_str().is_some_and(|b| bot_heads().iter().any(|h| h == b));
    }
    look_data()
        .legacy_palette
        .iter()
        .all(|(key, options)| l.get(key).and_then(Value::as_str).is_some_and(|v| options.iter().any(|o| o == v)))
}

/// Older checkpoints carry a palette and headpiece. Resolve them without changing their identity.
pub fn bot_for_look(look: &Value) -> String {
    if let Some(bot) = look.get("bot") {
        return bot.as_str().unwrap_or_default().to_string();
    }
    let field = |k: &str| look.get(k).and_then(Value::as_str).unwrap_or_default();
    let (body, top, accent) = (field("body"), field("top"), field("accent"));
    if body == "lilac" || top == "crystal" || top == "blade" {
        "quill".into()
    } else if body == "peach" || body == "butter" || accent == "ember" {
        "rivet".into()
    } else {
        "pip".into()
    }
}

/// Published language-model counts from each linked model card.
pub fn model_card(name: &str) -> Option<&'static Value> {
    look_data().model_catalog.get(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_loads() {
        assert!(gym_by_id("repo-repair").is_some());
        assert_eq!(realm_gyms().len(), 8);
        assert!(category_by_id(Some("finance")).is_some());
        assert!(model_card("GLM-5").is_some());
    }

    #[test]
    fn looks_resolve() {
        assert!(is_pet_look(Some(&json!({"bot": "relay"}))));
        assert!(!is_pet_look(Some(&json!({"bot": "nope"}))));
        assert!(is_pet_look(Some(&json!({"body": "mint", "accent": "teal", "top": "leaf", "eyes": "dots"}))));
        assert_eq!(bot_for_look(&json!({"body": "lilac"})), "quill");
        assert_eq!(default_portrait("local"), "scout");
        // Reference values computed with lib/creator-profiles.ts.
        assert_eq!(default_portrait("kestrel.sol"), "courier");
        assert_eq!(default_portrait("alice"), "scout");
    }
}
