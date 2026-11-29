//! Training runs that trainers report from outside the app (`lib/reported-runs.ts`):
//! `POST /v1/telemetry` with a trainer key, shown on that trainer's run monitor.
//!
//! The report schema is the zod schema of the TypeScript version, ported by
//! hand. Validation reports the first problem by its path, as zod's first
//! issue did, and the stored payload keeps zod's output exactly (schema key
//! order, trimmed labels, defaults filled in), so revisions written by the
//! old server compare equal.

use std::sync::OnceLock;

use regex::Regex;
use rusqlite::{params, OptionalExtension};
use serde::ser::{Serialize, SerializeMap, Serializer};
use serde_json::{json, Map, Value};

use crate::atlas_registry::{internal, with_db};
use crate::catalog::bot_heads;
use crate::http::{ApiError, ApiResult};
use crate::js::{self, is_safe_integer, now_ms};
use crate::monitor::{event_kinds, run_statuses, MonitorRun};

/* ---------- Ordered output ---------- */

/// zod's output: objects keep the schema's key order.
enum Out {
    Val(Value),
    Obj(Vec<(&'static str, Out)>),
    Arr(Vec<Out>),
}

impl Serialize for Out {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Out::Val(v) => v.serialize(s),
            Out::Arr(items) => items.serialize(s),
            Out::Obj(fields) => {
                let mut map = s.serialize_map(Some(fields.len()))?;
                for (k, v) in fields {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
        }
    }
}

/* ---------- Schema ---------- */

/// A validation failure: the path of the first issue, like `issues[0].path.join(".")`.
type Check<T> = Result<T, String>;

fn at(path: &str, key: impl std::fmt::Display) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).unwrap())
}

type Parser = fn(&Value, &str) -> Check<Out>;

fn number(v: &Value, path: &str) -> Check<f64> {
    v.as_f64().filter(|n| n.is_finite()).ok_or_else(|| path.to_string())
}

fn any_number(v: &Value, path: &str) -> Check<Out> {
    number(v, path).map(|n| Out::Val(js::number(n)))
}

/// `z.string().trim().min(1).max(120)`.
fn label(v: &Value, path: &str) -> Check<Out> {
    let s = v.as_str().map(str::trim).ok_or_else(|| path.to_string())?;
    if s.is_empty() || js::len(s) > 120 {
        return Err(path.into());
    }
    Ok(Out::Val(json!(s)))
}

fn matching(v: &Value, path: &str, re: &Regex) -> Check<Out> {
    match v.as_str() {
        Some(s) if re.is_match(s) => Ok(Out::Val(json!(s))),
        _ => Err(path.into()),
    }
}

fn id(v: &Value, path: &str) -> Check<Out> {
    static RE: OnceLock<Regex> = OnceLock::new();
    matching(v, path, re(&RE, r"^[a-zA-Z0-9._-]{1,80}$"))
}

fn checkpoint(v: &Value, path: &str) -> Check<Out> {
    static RE: OnceLock<Regex> = OnceLock::new();
    matching(v, path, re(&RE, r"^sha256:[a-f0-9]{64}$"))
}

fn signature(v: &Value, path: &str) -> Check<Out> {
    static RE: OnceLock<Regex> = OnceLock::new();
    matching(v, path, re(&RE, r"^[1-9A-HJ-NP-Za-km-z]{86,88}$"))
}

/// `z.int().min(0)`.
fn count(v: &Value, path: &str) -> Check<Out> {
    match number(v, path)? {
        n if is_safe_integer(n) && n >= 0.0 => Ok(Out::Val(js::number(n))),
        _ => Err(path.into()),
    }
}

/// `z.number().nonnegative()`.
fn amount(v: &Value, path: &str) -> Check<Out> {
    match number(v, path)? {
        n if n >= 0.0 => Ok(Out::Val(js::number(n))),
        _ => Err(path.into()),
    }
}

/// `z.int().positive().max(8.64e15)`.
fn timestamp(v: &Value, path: &str) -> Check<Out> {
    match number(v, path)? {
        n if is_safe_integer(n) && n > 0.0 && n <= 8.64e15 => Ok(Out::Val(js::number(n))),
        _ => Err(path.into()),
    }
}

fn boolean(v: &Value, path: &str) -> Check<Out> {
    v.as_bool().map(|b| Out::Val(json!(b))).ok_or_else(|| path.to_string())
}

fn one_of(v: &Value, path: &str, options: &[String]) -> Check<Out> {
    match v.as_str() {
        Some(s) if options.iter().any(|o| o == s) => Ok(Out::Val(json!(s))),
        _ => Err(path.into()),
    }
}

fn status(v: &Value, path: &str) -> Check<Out> {
    one_of(v, path, run_statuses())
}

fn kind(v: &Value, path: &str) -> Check<Out> {
    one_of(v, path, event_kinds())
}

fn head(v: &Value, path: &str) -> Check<Out> {
    one_of(v, path, bot_heads())
}

fn worker_state(v: &Value, path: &str) -> Check<Out> {
    static STATES: OnceLock<Vec<String>> = OnceLock::new();
    let states = STATES.get_or_init(|| ["Waiting", "Generating", "Grading", "Offline", "Finished"].map(String::from).to_vec());
    one_of(v, path, states)
}

fn attestation(v: &Value, path: &str) -> Check<Out> {
    static KINDS: OnceLock<Vec<String>> = OnceLock::new();
    let kinds = KINDS.get_or_init(|| ["SCC reported", "Off-chain authority reported", "Pending"].map(String::from).to_vec());
    one_of(v, path, kinds)
}

fn percent(v: &Value, path: &str) -> Check<Out> {
    match number(v, path)? {
        n if (0.0..=100.0).contains(&n) => Ok(Out::Val(js::number(n))),
        _ => Err(path.into()),
    }
}

/// How a field may be missing.
enum Field {
    Required(Parser),
    Optional(Parser),
    Default(Parser, fn() -> Out),
}

/// A strict object: every field in schema order, then any unrecognized key.
fn object(v: &Value, path: &str, shape: &[(&'static str, Field)]) -> Check<Out> {
    let map = v.as_object().ok_or_else(|| path.to_string())?;
    let mut out = Vec::new();
    for (key, field) in shape {
        let p = at(path, key);
        match (map.get(*key), field) {
            (Some(v), Field::Required(parse) | Field::Optional(parse) | Field::Default(parse, _)) => out.push((*key, parse(v, &p)?)),
            (None, Field::Required(_)) => return Err(p),
            (None, Field::Optional(_)) => {}
            (None, Field::Default(_, default)) => out.push((*key, default())),
        }
    }
    if map.keys().any(|k| !shape.iter().any(|(s, _)| s == k)) {
        return Err(path.into());
    }
    Ok(Out::Obj(out))
}

fn array(v: &Value, path: &str, max: usize, item: Parser) -> Check<Out> {
    let items = v.as_array().ok_or_else(|| path.to_string())?;
    let out = items.iter().enumerate().map(|(i, v)| item(v, &at(path, i))).collect::<Check<Vec<_>>>()?;
    if items.len() > max {
        return Err(path.into());
    }
    Ok(Out::Arr(out))
}

fn empty() -> Out {
    Out::Arr(vec![])
}

fn reward_point(v: &Value, path: &str) -> Check<Out> {
    object(v, path, &[("reps", Field::Required(count)), ("reward", Field::Required(any_number))])
}

fn score_point(v: &Value, path: &str) -> Check<Out> {
    object(v, path, &[("reps", Field::Required(count)), ("score", Field::Required(any_number))])
}

fn reward_series(v: &Value, path: &str) -> Check<Out> {
    array(v, path, 512, reward_point)
}

fn grader_series(v: &Value, path: &str) -> Check<Out> {
    array(v, path, 512, score_point)
}

fn skills(v: &Value, path: &str) -> Check<Out> {
    array(v, path, 128, label)
}

fn model(v: &Value, path: &str) -> Check<Out> {
    object(
        v,
        path,
        &[
            ("id", Field::Required(id)),
            ("name", Field::Required(label)),
            ("head", Field::Default(head, || Out::Val(json!("relay")))),
        ],
    )
}

fn worker(v: &Value, path: &str) -> Check<Out> {
    object(
        v,
        path,
        &[
            ("id", Field::Required(id)),
            ("trainer", Field::Optional(label)),
            ("state", Field::Required(worker_state)),
            ("checkpoint", Field::Optional(checkpoint)),
            ("reps", Field::Optional(count)),
            ("latencyMs", Field::Optional(amount)),
            ("task", Field::Optional(id)),
            ("heartbeatAt", Field::Optional(timestamp)),
        ],
    )
}

fn workers(v: &Value, path: &str) -> Check<Out> {
    array(v, path, 512, worker)
}

fn event(v: &Value, path: &str) -> Check<Out> {
    let out = object(
        v,
        path,
        &[
            ("seq", Field::Required(count)),
            ("at", Field::Required(timestamp)),
            ("kind", Field::Required(kind)),
            ("group", Field::Optional(label)),
            ("trainer", Field::Optional(label)),
            ("worker", Field::Optional(id)),
            ("reps", Field::Optional(count)),
            ("reward", Field::Optional(any_number)),
            ("amount", Field::Optional(amount)),
            ("latencyMs", Field::Optional(amount)),
            ("signature", Field::Optional(signature)),
        ],
    )?;
    // Rewards belong to successful grades.
    if v.get("reward").is_some() && v.get("kind").and_then(Value::as_str) != Some("graded") {
        return Err(path.into());
    }
    Ok(out)
}

fn events(v: &Value, path: &str) -> Check<Out> {
    array(v, path, 512, event)
}

fn evaluation(v: &Value, path: &str) -> Check<Out> {
    object(v, path, &[("before", Field::Optional(percent)), ("after", Field::Required(percent))])
}

fn report(v: &Value) -> Check<Out> {
    object(
        v,
        "",
        &[
            ("revision", Field::Required(count)),
            ("id", Field::Required(id)),
            ("startedAt", Field::Required(timestamp)),
            ("status", Field::Required(status)),
            ("gymId", Field::Required(id)),
            ("gym", Field::Required(label)),
            ("model", Field::Required(model)),
            ("skills", Field::Required(skills)),
            ("checkpoint", Field::Required(checkpoint)),
            ("graderVersion", Field::Required(checkpoint)),
            ("reps", Field::Required(count)),
            ("target", Field::Optional(count)),
            ("budget", Field::Optional(amount)),
            ("accepted", Field::Optional(amount)),
            ("reserved", Field::Optional(amount)),
            ("settled", Field::Optional(amount)),
            ("step", Field::Optional(count)),
            ("attestation", Field::Optional(attestation)),
            ("history", Field::Default(reward_series, empty)),
            ("scoreHistory", Field::Optional(grader_series)),
            ("rolloutScores", Field::Optional(grader_series)),
            ("shareGradingVolume", Field::Optional(boolean)),
            ("workers", Field::Default(workers, empty)),
            ("events", Field::Default(events, empty)),
            ("evaluation", Field::Optional(evaluation)),
        ],
    )
}

/* ---------- Storage ---------- */

const TABLE: &str =
    "CREATE TABLE IF NOT EXISTS run_reports (trainer TEXT, id TEXT, revision INTEGER, payload TEXT, updated INTEGER, PRIMARY KEY(trainer,id))";

fn sql<T>(r: rusqlite::Result<T>) -> ApiResult<T> {
    r.map_err(internal)
}

/// Saves a trainer's report. A revision replaces the stored one only if it is newer;
/// re-sending the stored revision unchanged is accepted.
pub fn save_report(trainer: &str, body: &Value) -> ApiResult<Value> {
    let parsed = report(body).map_err(|path| ApiError::bad_request(format!("Invalid telemetry field: {path}")))?;
    let mut seqs: Vec<f64> =
        body["events"].as_array().map(|e| e.iter().filter_map(|e| e["seq"].as_f64()).collect()).unwrap_or_default();
    let total = seqs.len();
    seqs.sort_by(f64::total_cmp);
    seqs.dedup();
    if seqs.len() != total {
        return Err(ApiError::bad_request("Event sequence numbers must be unique."));
    }
    let payload = serde_json::to_string(&parsed).map_err(internal)?;
    let id = body["id"].as_str().unwrap_or_default().to_string();
    let revision = body["revision"].as_f64().unwrap_or_default() as i64;
    with_db(|db| {
        sql(db.execute_batch(TABLE))?;
        let updated = sql(db.execute(
            "INSERT INTO run_reports VALUES (?,?,?,?,?) ON CONFLICT(trainer,id) DO UPDATE SET
    revision=excluded.revision,payload=excluded.payload,updated=excluded.updated WHERE excluded.revision>run_reports.revision",
            params![trainer, id, revision, payload, now_ms()],
        ))?;
        if updated == 0 {
            let stored: Option<String> = sql(db
                .query_row("SELECT payload FROM run_reports WHERE trainer=? AND id=?", [trainer, &id], |r| r.get(0))
                .optional())?;
            if stored.as_deref() != Some(payload.as_str()) {
                return Err(ApiError::new(409, "Send a newer run revision."));
            }
        }
        Ok(())
    })?;
    Ok(json!({ "id": format!("external-{id}"), "revision": revision }))
}

fn as_rewards(series: &Value) -> Value {
    match series.as_array() {
        Some(points) => points.iter().map(|p| json!({ "reps": p["reps"], "reward": p["score"] })).collect(),
        None => Value::Null,
    }
}

/// This trainer's reported runs, as monitor runs.
pub fn reported_runs(trainer: &str) -> ApiResult<Vec<MonitorRun>> {
    let rows: Vec<(String, i64)> = with_db(|db| {
        sql(db.execute_batch(TABLE))?;
        let mut stmt = sql(db.prepare("SELECT payload,updated FROM run_reports WHERE trainer=?"))?;
        let rows = sql(stmt.query_map([trainer], |r| Ok((r.get(0)?, r.get(1)?))))?;
        sql(rows.collect())
    })?;
    rows.into_iter()
        .map(|(payload, updated)| {
            let mut r: Map<String, Value> = serde_json::from_str(&payload).map_err(internal)?;
            let id = format!("external-{}", r.get("id").and_then(Value::as_str).unwrap_or_default());
            r.insert("id".into(), json!(id));
            r.insert("source".into(), json!("Reported"));
            for key in ["scoreHistory", "rolloutScores"] {
                match r.get(key).map(as_rewards) {
                    Some(Value::Null) | None => r.remove(key),
                    Some(series) => r.insert(key.into(), series),
                };
            }
            if let Some(Value::Object(model)) = r.get_mut("model") {
                model.insert("trainer".into(), json!(trainer));
            }
            r.insert("updatedAt".into(), json!(updated));
            if let Some(Value::Array(events)) = r.get_mut("events") {
                events.sort_by(|a, b| a["seq"].as_f64().unwrap_or(0.0).total_cmp(&b["seq"].as_f64().unwrap_or(0.0)));
            }
            serde_json::from_value(Value::Object(r)).map_err(internal)
        })
        .collect()
}

/// One cumulative amount per consenting trainer/run; local previews never contribute.
pub fn public_grading_volume_cents(gym: &str) -> ApiResult<i64> {
    with_db(|db| {
        sql(db.execute_batch(TABLE))?;
        let cents: f64 = sql(db.query_row(
            "SELECT coalesce(sum(round(json_extract(payload,'$.accepted') * 100)), 0) AS cents
    FROM run_reports WHERE json_extract(payload,'$.gymId')=? AND json_extract(payload,'$.shareGradingVolume')=1",
            [gym],
            |r| r.get(0),
        ))?;
        Ok(cents as i64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha() -> String {
        format!("sha256:{}", "a".repeat(64))
    }

    fn valid() -> Value {
        json!({
            "revision": 1.0, "id": "run-1", "startedAt": 1_700_000_000_000_i64, "status": "Training",
            "gymId": "accounting", "gym": " Accounting ", "model": { "name": "Bot", "id": "m1" },
            "skills": ["Reconciliation"], "checkpoint": sha(), "graderVersion": sha(), "reps": 16,
            "events": [{ "seq": 1, "at": 1_700_000_000_000_i64, "kind": "graded", "reward": 0.5 }],
        })
    }

    #[test]
    fn output_matches_zod() {
        let out = serde_json::to_string(&report(&valid()).unwrap()).unwrap();
        let sha = sha();
        assert_eq!(
            out,
            format!(
                r#"{{"revision":1,"id":"run-1","startedAt":1700000000000,"status":"Training","gymId":"accounting","gym":"Accounting","model":{{"id":"m1","name":"Bot","head":"relay"}},"skills":["Reconciliation"],"checkpoint":"{sha}","graderVersion":"{sha}","reps":16,"history":[],"workers":[],"events":[{{"seq":1,"at":1700000000000,"kind":"graded","reward":0.5}}]}}"#
            )
        );
    }

    #[test]
    fn first_issue_path_matches_zod() {
        let mut v = valid();
        v["extra"] = json!(1);
        assert_eq!(report(&v).err().unwrap(), "");
        let mut v = valid();
        v["events"][0]["kind"] = json!("voucher");
        assert_eq!(report(&v).err().unwrap(), "events.0");
        let mut v = valid();
        v["revision"] = json!(1.5);
        v["model"] = json!({ "id": "m", "zzz": 1 });
        assert_eq!(report(&v).err().unwrap(), "revision");
        let mut v = valid();
        v["model"] = json!({ "id": "m", "name": "x", "zzz": 1 });
        assert_eq!(report(&v).err().unwrap(), "model");
        assert_eq!(report(&json!([1])).err().unwrap(), "");
    }
}
