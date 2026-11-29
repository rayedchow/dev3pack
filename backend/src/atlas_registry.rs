//! The realm atlas registry (`lib/atlas-registry.ts`): Gyms that creators
//! publish, paid training sessions, bot sessions, sealed results and their
//! attestations, and model submissions.
//!
//! Kept in SQLite at `$MODELMON_DATA_DIR/atlas.sqlite` (default
//! `~/.local/share/modelmon/atlas.sqlite`), with the same schema and queries
//! as the TypeScript version so an existing database keeps working.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::catalog::{
    self, categories, default_portrait, developers, eligible, gym_by_id, gym_sign, is_difficulty, is_trainer_sprite,
    realm_gyms, realms, station_props, training_examples, GymCreator, PublicSample, RealmGym, Skill,
};
use crate::chain;
use crate::http::{ApiError, ApiResult};
use crate::js::{self, now_ms};
use crate::monitor::RunGymProfile;
use crate::service::{get_model, ranking_bots, RankedBot};
use crate::sim::{simulated_sealed_score, BASELINE};

/* ---------- Connection ---------- */

const SCHEMA: &str = "PRAGMA busy_timeout=5000;
    PRAGMA journal_mode=WAL;
    CREATE TABLE IF NOT EXISTS gyms (id TEXT PRIMARY KEY, definition TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS transactions (id TEXT PRIMARY KEY, gym TEXT NOT NULL, request TEXT NOT NULL,
      amount_cents INTEGER NOT NULL, reps INTEGER NOT NULL, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
    CREATE INDEX IF NOT EXISTS transactions_gym ON transactions(gym);
    CREATE TABLE IF NOT EXISTS session_bots (session TEXT PRIMARY KEY, bot TEXT NOT NULL, profile TEXT NOT NULL, ready_at INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS sealed_results (session TEXT PRIMARY KEY, bot TEXT NOT NULL, gym TEXT NOT NULL, score INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS evaluation_attestations (
      session TEXT PRIMARY KEY, reference TEXT NOT NULL, issued_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
    CREATE TABLE IF NOT EXISTS model_submissions (
      id TEXT PRIMARY KEY, gym TEXT NOT NULL, task TEXT NOT NULL, bot TEXT NOT NULL, output TEXT NOT NULL,
      created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
    CREATE INDEX IF NOT EXISTS sealed_results_bot ON sealed_results(bot,gym);";

/// An unexpected server-side failure: logged, and reported as the generic 500 the app shows.
pub fn internal(err: impl std::fmt::Display) -> ApiError {
    tracing::error!("{err}");
    ApiError::new(500, "Something went wrong on the server.")
}

fn data_dir() -> PathBuf {
    match std::env::var("MODELMON_DATA_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local").join("share").join("modelmon"),
    }
}

fn open() -> anyhow::Result<Connection> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let conn = Connection::open(dir.join("atlas.sqlite"))?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// Runs `f` with the atlas database (opened and migrated on first use).
pub fn with_db<T>(f: impl FnOnce(&mut Connection) -> ApiResult<T>) -> ApiResult<T> {
    static CONN: OnceLock<Mutex<Connection>> = OnceLock::new();
    let conn = match CONN.get() {
        Some(c) => c,
        None => {
            let c = open().map_err(internal)?;
            CONN.get_or_init(|| Mutex::new(c))
        }
    };
    let mut guard = conn.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut guard)
}

trait Sql<T> {
    /// Maps a database error to the generic 500.
    fn sql(self) -> ApiResult<T>;
}

impl<T> Sql<T> for rusqlite::Result<T> {
    fn sql(self) -> ApiResult<T> {
        self.map_err(internal)
    }
}

/* ---------- Validation ---------- */

fn invalid<T>(message: impl Into<String>) -> ApiResult<T> {
    Err(ApiError::bad_request(message))
}

fn object(value: Option<&Value>) -> ApiResult<&Map<String, Value>> {
    match value {
        Some(Value::Object(m)) => Ok(m),
        _ => invalid("Expected a JSON object."),
    }
}

fn label(value: Option<&Value>, max: usize, title: &str) -> ApiResult<String> {
    match value.and_then(Value::as_str).map(str::trim) {
        Some(s) if !s.is_empty() && js::len(s) <= max => Ok(s.to_string()),
        _ => invalid(format!("Enter a {title} of 1–{max} characters.")),
    }
}

fn sample_input(value: Option<&Value>) -> ApiResult<Option<Value>> {
    let Some(value) = value else { return Ok(None) };
    object(Some(value))?;
    if js::json_len(value) > 16000 {
        return invalid("Keep each public sample input under 16,000 characters.");
    }
    Ok(Some(value.clone()))
}

fn count(value: Option<&Value>, title: &str, max: i64) -> ApiResult<i64> {
    match js::safe_integer(value) {
        Some(n) if (0..=max).contains(&n) => Ok(n),
        _ => invalid(format!("Invalid {title}.")),
    }
}

const MAX_COUNT: i64 = 1_000_000_000;

/// `count(value ?? 0, ...)`.
fn count_or_zero(value: Option<&Value>, title: &str, max: i64) -> ApiResult<i64> {
    match value {
        None | Some(Value::Null) => count(Some(&json!(0)), title, max),
        v => count(v, title, max),
    }
}

/// Lower-case ASCII slug, with accents folded (`NFKD`, combining marks dropped).
pub fn slug(s: &str) -> String {
    let folded: String = s.to_lowercase().nfkd().filter(|c| !('\u{0300}'..='\u{036f}').contains(c)).collect();
    let mut out = String::new();
    let mut dash = false;
    for c in folded.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c);
        } else {
            dash = true;
        }
    }
    // A leading run becomes a leading dash, which the slug drops; a trailing run likewise.
    out
}

/* ---------- Gyms ---------- */

fn parse_gym(definition: &str) -> ApiResult<RealmGym> {
    serde_json::from_str(definition).map_err(internal)
}

/// The built-in realm Gyms, then every published one in creation order.
pub fn list_atlas_gyms() -> ApiResult<Vec<RealmGym>> {
    let definitions: Vec<String> = with_db(|db| {
        let mut stmt = db.prepare("SELECT definition FROM gyms ORDER BY rowid").sql()?;
        let rows = stmt.query_map([], |r| r.get(0)).sql()?;
        rows.collect::<Result<_, _>>().sql()
    })?;
    let mut profiles: Vec<(String, String)> =
        developers().values().map(|p| (p.handle.to_lowercase(), p.avatar.clone())).collect();
    let mut gyms = realm_gyms().to_vec();
    for definition in definitions {
        let mut gym = parse_gym(&definition)?;
        if let Some(creator) = &mut gym.creator {
            let handle = creator.handle.to_lowercase();
            let avatar = profiles.iter().find(|(h, _)| *h == handle).map_or_else(|| creator.avatar.clone(), |(_, a)| a.clone());
            creator.avatar = avatar.clone();
            match profiles.iter_mut().find(|(h, _)| *h == handle) {
                Some(slot) => slot.1 = avatar,
                None => profiles.push((handle, avatar)),
            }
        }
        gyms.push(gym);
    }
    Ok(gyms)
}

pub fn find_atlas_gym(id: &str) -> ApiResult<Option<RealmGym>> {
    if let Some(gym) = realm_gyms().iter().find(|g| g.id == id) {
        return Ok(Some(gym.clone()));
    }
    let definition: Option<String> = with_db(|db| {
        db.query_row("SELECT definition FROM gyms WHERE id=?", [id], |r| r.get(0)).optional().sql()
    })?;
    let Some(definition) = definition else { return Ok(None) };
    let mut gym = parse_gym(&definition)?;
    if let Some(creator) = &mut gym.creator {
        if let Some(avatar) = creator_profile(&creator.handle)?.avatar {
            creator.avatar = avatar;
        }
    }
    Ok(Some(gym))
}

pub fn require_atlas_gym(id: &str) -> ApiResult<RealmGym> {
    find_atlas_gym(id)?.ok_or_else(|| ApiError::not_found("Gym not found."))
}

/// Resolve the same Gym identity used by its map sign or registry entry.
pub fn find_run_gym_profile(id: &str) -> ApiResult<Option<RunGymProfile>> {
    if let Some(atlas) = find_atlas_gym(id)? {
        let sign = gym_sign(&atlas);
        return Ok(Some(RunGymProfile {
            name: atlas.name.clone(),
            domain: realms().iter().find(|r| r.id == atlas.realm).map(|r| r.name.clone()),
            byline: sign.name,
            image: sign.image,
            portrait: if sign.creator.is_some() { "avatar" } else { "logo" }.into(),
            benchmark: sign.reference.and_then(|r| r["name"].as_str()).map(String::from),
        }));
    }
    let Some(gym) = gym_by_id(id) else { return Ok(None) };
    let handle = &gym.leader.handle;
    let avatar = creator_profile(handle)?.avatar.unwrap_or_else(|| default_portrait(handle).to_string());
    Ok(Some(RunGymProfile {
        name: gym.name.clone(),
        domain: categories().iter().find(|c| c.id == gym.category).map(|c| c.name.clone()),
        byline: format!("@{handle}"),
        image: format!("/trainers/{avatar}.png"),
        portrait: "avatar".into(),
        benchmark: None,
    }))
}

#[derive(Debug, Clone, Serialize)]
pub struct CreatorProfile {
    pub handle: String,
    pub avatar: Option<String>,
}

/// Read the original creator portrait, including previously published Gym records.
pub fn creator_profile(handle: &str) -> ApiResult<CreatorProfile> {
    let lower = handle.to_lowercase();
    if let Some(seeded) = developers().values().find(|p| p.handle.to_lowercase() == lower) {
        return Ok(CreatorProfile { handle: seeded.handle.clone(), avatar: Some(seeded.avatar.clone()) });
    }
    let prior: Option<Value> = with_db(|db| {
        db.query_row(
            "SELECT json_extract(definition, '$.creator.avatar') AS avatar FROM gyms WHERE json_extract(definition, '$.creator.handle') = ? COLLATE NOCASE ORDER BY rowid LIMIT 1",
            [handle],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .sql()
        .map(|v| v.flatten().map(Value::String))
    })?;
    Ok(CreatorProfile { handle: handle.to_string(), avatar: is_trainer_sprite(prior.as_ref()).map(String::from) })
}

fn parse_skill(value: &Value, ids: &mut Vec<String>) -> ApiResult<Skill> {
    let s = object(Some(value))?;
    let name = label(s.get("name"), 72, "class name")?;
    let id = match slug(&name) {
        slug if slug.is_empty() => format!("class-{}", ids.len() + 1),
        slug => slug,
    };
    if ids.contains(&id) {
        return invalid("Class names must be distinct.");
    }
    ids.push(id.clone());
    let prop = match s.get("prop").and_then(Value::as_str) {
        Some(p) if station_props().iter().any(|x| x == p) => p.to_string(),
        _ => return invalid("Choose a supported station furnishing."),
    };
    let training = match s.get("training") {
        Some(Value::Array(t)) if t.len() == 3 => t,
        _ => return invalid("Supply the beginner, intermediate and advanced task counts."),
    };
    let additional = match s.get("additionalSamples") {
        None => None,
        Some(Value::Array(a)) if a.len() <= 15 => Some(a),
        Some(_) => return invalid("Provide up to sixteen samples per class."),
    };
    if s.contains_key("sampleInput") && !js::truthy(s.get("example")) {
        return invalid("Add a prompt for the sample input.");
    }
    let additional_samples = match additional {
        None => None,
        Some(items) => Some(
            items
                .iter()
                .map(|v| {
                    let sample = object(Some(v))?;
                    Ok(PublicSample {
                        prompt: label(sample.get("prompt"), 500, "sample prompt")?,
                        input: sample_input(sample.get("input"))?,
                    })
                })
                .collect::<ApiResult<Vec<_>>>()?,
        ),
    };
    Ok(Skill {
        id,
        name,
        prop,
        sample_input: sample_input(s.get("sampleInput"))?,
        additional_samples,
        training: training.iter().map(|v| count(Some(v), "task count", 1_000_000)).collect::<ApiResult<_>>()?,
        example: Some(if js::truthy(s.get("example")) { label(s.get("example"), 500, "example")? } else { String::new() }),
        records: None,
    })
}

fn handle_ok(handle: &str) -> bool {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)^[a-z0-9][a-z0-9._-]*$").unwrap()).is_match(handle)
}

/// Publishes a new Gym on the atlas.
pub fn create_atlas_gym(body: &Value) -> ApiResult<RealmGym> {
    let input = object(Some(body))?;
    let name = label(input.get("name"), 72, "gym name")?;
    let Some(realm) = realms().iter().find(|r| input.get("realm").and_then(Value::as_str) == Some(r.id.as_str())) else {
        return invalid("Choose a domain.");
    };
    let skills_in = match input.get("skills") {
        Some(Value::Array(s)) if !s.is_empty() && s.len() <= 100 => s,
        _ => return invalid("Provide 1–100 training classes."),
    };
    let mut ids = Vec::new();
    let skills = skills_in.iter().map(|v| parse_skill(v, &mut ids)).collect::<ApiResult<Vec<_>>>()?;
    let submitted = match input.get("creator") {
        None => None,
        value => Some(object(value)?),
    };
    let handle = match submitted {
        Some(c) => label(c.get("handle"), 32, "creator handle")?,
        None => "local".to_string(),
    };
    if !handle_ok(&handle) {
        return invalid("Use letters, numbers, dots, underscores or hyphens in the creator handle.");
    }
    let avatar = match creator_profile(&handle)?.avatar {
        Some(a) => a,
        None => is_trainer_sprite(submitted.and_then(|c| c.get("avatar")))
            .unwrap_or_else(|| default_portrait(&handle))
            .to_string(),
    };
    let id = match slug(&name) {
        s if s.is_empty() => format!("gym-{}", js::uuid()),
        s => s,
    };
    let gym = RealmGym {
        creator: Some(GymCreator { handle, avatar }),
        id,
        name,
        realm: realm.id.clone(),
        description: if js::truthy(input.get("description")) { label(input.get("description"), 400, "description")? } else { String::new() },
        skills,
        cents: count_or_zero(input.get("cents"), "price in cents", 10000)?,
        development: count_or_zero(input.get("development"), "development tasks", MAX_COUNT)?,
        held_out: count_or_zero(input.get("heldOut"), "evaluation tasks", MAX_COUNT)?,
        source: None,
    };
    let taken = gym_by_id(&gym.id).is_some() || realm_gyms().iter().any(|g| g.id == gym.id) || gym.id == "search";
    let definition = serde_json::to_string(&gym).map_err(internal)?;
    let inserted = !taken
        && with_db(|db| {
            db.execute("INSERT OR IGNORE INTO gyms(id,definition) VALUES (?,?)", params![gym.id, definition]).sql()
        })? > 0;
    if !inserted {
        return Err(ApiError::new(409, "A gym already uses that name. Choose another."));
    }
    Ok(gym)
}

#[derive(Debug, Clone, Serialize)]
pub struct GymActivity {
    pub transactions: i64,
    pub cents: i64,
}

fn activity(db: &Connection, id: &str) -> ApiResult<GymActivity> {
    db.query_row(
        "SELECT count(*) AS transactions, coalesce(sum(amount_cents),0) AS cents FROM transactions WHERE gym=?",
        [id],
        |r| Ok(GymActivity { transactions: r.get(0)?, cents: r.get(1)? }),
    )
    .sql()
}

pub fn gym_activity(id: &str) -> ApiResult<GymActivity> {
    with_db(|db| activity(db, id))
}

/// `"2026-01-02 03:04:05"` (SQLite `CURRENT_TIMESTAMP`, UTC) as ISO.
pub fn sqlite_iso(at: &str) -> String {
    format!("{}Z", at.replace(' ', "T"))
}

/// Sealed results of demo bot sessions at this Gym, newest first.
pub fn demo_gym_attestations(id: &str) -> ApiResult<Value> {
    let records = with_db(|db| {
        let mut stmt = db
            .prepare(
                "SELECT a.reference,a.issued_at,r.score,s.profile FROM evaluation_attestations a
 JOIN sealed_results r ON r.session=a.session JOIN session_bots s ON s.session=a.session
 WHERE r.gym=? ORDER BY a.rowid DESC",
            )
            .sql()?;
        let rows = stmt
            .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?, r.get::<_, String>(3)?)))
            .sql()?;
        rows.collect::<Result<Vec<_>, _>>().sql()
    })?;
    let records: Vec<Value> = records
        .into_iter()
        .map(|(reference, issued_at, score, profile)| {
            let bot = serde_json::from_str::<Value>(&profile).ok().and_then(|p| p.get("name").cloned());
            json!({ "reference": reference, "issuedAt": sqlite_iso(&issued_at), "score": score, "bot": bot })
        })
        .collect();
    Ok(json!({ "network": "demo", "records": records }))
}

/* ---------- Sessions ---------- */

pub fn accept_model_submission(id: &str, body: &Value) -> ApiResult<Value> {
    let gym = require_atlas_gym(id)?;
    let input = object(Some(body))?;
    let task_id = input.get("taskId");
    let task = training_examples(&gym).into_iter().find(|t| t.get("id") == task_id && task_id.is_some_and(Value::is_string));
    let Some(task) = task else { return invalid("Choose a published training example from this gym.") };
    let task_id = task["id"].as_str().unwrap_or_default().to_string();
    let bot = get_model(&label(input.get("botId"), 80, "bot ID")?)?;
    let output = label(input.get("output"), 32000, "model response")?;
    let submission = js::uuid();
    with_db(|db| {
        db.execute(
            "INSERT INTO model_submissions(id,gym,task,bot,output) VALUES (?,?,?,?,?)",
            params![submission, id, task_id, bot.id, output],
        )
        .sql()
    })?;
    Ok(json!({ "id": submission, "gymId": id, "taskId": task_id, "botId": bot.id, "status": "received" }))
}

/// Records a paid training session (idempotent on `requestId`) and, with a bot, its demo training run.
pub fn record_session(id: &str, body: &Value) -> ApiResult<GymActivity> {
    let gym = require_atlas_gym(id)?;
    let input = object(Some(body))?;
    let key = label(input.get("requestId"), 64, "request ID")?;
    let tasks = count(input.get("tasks"), "task count", MAX_COUNT)?;
    let rollouts = count(input.get("rollouts"), "rollouts", 32)?;
    let difficulty = input.get("difficulty").and_then(Value::as_str).filter(|d| is_difficulty(d));
    let (Some(difficulty), true, true) = (difficulty, tasks != 0, [4, 8, 16, 32].contains(&rollouts)) else {
        return invalid("Invalid session configuration.");
    };
    let skills = match input.get("skills") {
        Some(Value::Array(s)) if !s.is_empty() && s.iter().all(Value::is_string) => s,
        _ => return invalid("Select training classes."),
    };
    let mut skills: Vec<String> = skills.iter().filter_map(|s| s.as_str().map(String::from)).collect();
    skills.sort();
    skills.dedup();
    let chosen = skills
        .iter()
        .map(|s| gym.skills.iter().find(|v| v.id == *s).ok_or_else(|| ApiError::bad_request("Unknown training class.")))
        .collect::<ApiResult<Vec<_>>>()?;
    if tasks > chosen.iter().map(|s| eligible(s, difficulty)).sum::<i64>() {
        return invalid("The selected classes have insufficient training tasks.");
    }
    let bot = match input.get("botId") {
        None => None,
        value => Some(get_model(&label(value, 80, "bot ID")?)?),
    };
    let mut request = vec![json!(id), json!(skills), json!(difficulty), json!(tasks), json!(rollouts)];
    if let Some(bot) = &bot {
        request.push(json!(bot.id));
    }
    let request = Value::Array(request).to_string();
    with_db(|db| {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).sql()?;
        let added = tx
            .execute(
                "INSERT OR IGNORE INTO transactions(id,gym,request,amount_cents,reps) VALUES(?,?,?,?,?)",
                params![key, id, request, tasks * rollouts * gym.cents, tasks * rollouts],
            )
            .sql()?;
        let stored: Option<String> =
            tx.query_row("SELECT request FROM transactions WHERE id=?", [&key], |r| r.get(0)).optional().sql()?;
        if stored.as_deref() != Some(request.as_str()) {
            return Err(ApiError::new(409, "Request ID already belongs to another session."));
        }
        if let (true, Some(bot)) = (added > 0, &bot) {
            let started_at = now_ms();
            let profile = json!({
                "id": bot.id,
                "name": bot.name,
                "trainer": bot.trainer,
                "head": catalog::bot_for_look(&bot.look),
                "scores": [],
                "checkpoint": bot.hash,
                "startedAt": started_at,
            });
            tx.execute(
                "INSERT INTO session_bots VALUES(?,?,?,?)",
                params![key, bot.id, profile.to_string(), started_at + 24_000],
            )
            .sql()?;
        }
        tx.commit().sql()?;
        activity(db, id)
    })
}

/// Runs the sealed evaluation for a finished bot session, once, and attests the result.
pub fn evaluate_session(id: &str, body: &Value) -> ApiResult<Value> {
    let gym = require_atlas_gym(id)?;
    let session = label(object(Some(body))?.get("requestId"), 64, "session ID")?;
    if gym.held_out == 0 {
        return Err(ApiError::new(409, "This gym has no held-out evaluation tasks."));
    }
    with_db(|db| {
        let score = {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).sql()?;
            let run: Option<(String, i64, i64)> = tx
                .query_row(
                    "SELECT s.bot, s.ready_at, t.reps FROM session_bots s JOIN transactions t ON t.id=s.session WHERE t.gym=? AND s.session=?",
                    [id, &session],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .sql()?;
            let Some((bot, ready_at, reps)) = run else {
                return Err(ApiError::not_found("This gym has no matching bot session."));
            };
            if now_ms() < ready_at {
                return Err(ApiError::new(409, "Training is still running."));
            }
            let existing: Option<f64> =
                tx.query_row("SELECT score FROM sealed_results WHERE session=?", [&session], |r| r.get(0)).optional().sql()?;
            let score = match existing {
                Some(score) => score,
                None => {
                    let prior: Option<f64> = tx
                        .query_row(
                            "SELECT score FROM sealed_results WHERE gym=? AND bot=? ORDER BY rowid DESC LIMIT 1",
                            [id, &bot],
                            |r| r.get(0),
                        )
                        .optional()
                        .sql()?;
                    let progress = (reps as f64 / (gym.held_out.max(1) as f64)).min(1.0);
                    let score = simulated_sealed_score(prior.unwrap_or(BASELINE), progress);
                    tx.execute("INSERT INTO sealed_results VALUES(?,?,?,?)", params![session, bot, id, score as i64]).sql()?;
                    score
                }
            };
            tx.commit().sql()?;
            score
        };
        let attested: Option<i64> = db
            .query_row("SELECT 1 FROM evaluation_attestations WHERE session=?", [&session], |r| r.get(0))
            .optional()
            .sql()?;
        if attested.is_none() {
            // A real attestation would sign {gym, session, bot, score}; the mock only needs the key.
            let tx = chain::attest("badge", Some(&format!("atlas/{session}")));
            db.execute("INSERT OR IGNORE INTO evaluation_attestations(session,reference) VALUES (?,?)", params![session, tx])
                .sql()?;
        }
        Ok(json!({ "score": score }))
    })
}

/// The league's bots: rival demo bots and this server's models, plus every
/// Atlas bot session's latest sealed score per Gym.
pub fn list_league_bots() -> ApiResult<Vec<RankedBot>> {
    let mut bots = ranking_bots();
    let names: Vec<(String, String)> = list_atlas_gyms()?.into_iter().map(|g| (g.id, g.name)).collect();
    let rows = with_db(|db| {
        let mut stmt = db
            .prepare("SELECT r.bot,r.gym,r.score,s.profile FROM sealed_results r JOIN session_bots s ON s.session=r.session ORDER BY r.rowid")
            .sql()?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, f64>(2)?, r.get::<_, String>(3)?)))
            .sql()?;
        rows.collect::<Result<Vec<_>, _>>().sql()
    })?;
    for (bot_id, gym, score, profile) in rows {
        let index = match bots.iter().position(|b| b.id == bot_id) {
            Some(i) => i,
            None => {
                let profile: RankedBot = serde_json::from_str(&profile).map_err(internal)?;
                // Keyed by the profile's own id, like `bots.set(bot.id, bot)`.
                match bots.iter().position(|b| b.id == profile.id) {
                    Some(i) => {
                        bots[i] = profile;
                        i
                    }
                    None => {
                        bots.push(profile);
                        bots.len() - 1
                    }
                }
            }
        };
        let bot = &mut bots[index];
        bot.scores.retain(|s| s.gym_id != gym);
        let gym_name = names.iter().find(|(id, _)| *id == gym).map_or_else(|| gym.clone(), |(_, n)| n.clone());
        bot.scores.push(crate::service::BotScore { gym_id: gym, score, gym_name });
    }
    Ok(bots)
}

/* ---------- Monitor and packages ---------- */

/// One Atlas bot session, as the run monitor shows it.
pub struct AtlasSession {
    pub session: String,
    pub profile: String,
    pub ready_at: i64,
    pub gym: String,
    pub request: String,
    pub reps: i64,
    pub amount_cents: i64,
    pub score: Option<f64>,
    pub issued_at: Option<String>,
}

pub fn atlas_sessions() -> ApiResult<Vec<AtlasSession>> {
    with_db(|db| {
        let mut stmt = db
            .prepare(
                "SELECT s.session,s.profile,s.ready_at,t.gym,t.request,t.reps,t.amount_cents,
    r.score,a.issued_at FROM session_bots s JOIN transactions t ON t.id=s.session
    LEFT JOIN sealed_results r ON r.session=s.session LEFT JOIN evaluation_attestations a ON a.session=s.session",
            )
            .sql()?;
        let rows = stmt
            .query_map([], |r| {
                Ok(AtlasSession {
                    session: r.get(0)?,
                    profile: r.get(1)?,
                    ready_at: r.get(2)?,
                    gym: r.get(3)?,
                    request: r.get(4)?,
                    reps: r.get(5)?,
                    amount_cents: r.get(6)?,
                    score: r.get(7)?,
                    issued_at: r.get(8)?,
                })
            })
            .sql()?;
        rows.collect::<Result<Vec<_>, _>>().sql()
    })
}

/// Stores an encrypted Gym package for the grader to import. The web host never opens it.
pub fn store_sealed_package(creator: &str, gym: &str, digest: &str, sealed_box: &[u8]) -> ApiResult<()> {
    with_db(|db| {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS sealed_packages(creator TEXT,gym TEXT,digest TEXT,box BLOB,PRIMARY KEY(creator,gym,digest))",
        )
        .sql()?;
        db.execute("INSERT OR IGNORE INTO sealed_packages VALUES(?,?,?,?)", params![creator, gym, digest, sealed_box]).sql()?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_fold_accents_and_punctuation() {
        assert_eq!(slug("Modélmon  Gym!"), "modelmon-gym");
        assert_eq!(slug("--Ledger & Books--"), "ledger-books");
        assert_eq!(slug("!!!"), "");
    }
}
