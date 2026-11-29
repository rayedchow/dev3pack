//! Overlays a catalogue Gym with what is actually onchain, for Gyms sealed and
//! listed on devnet (`lib/server/live-gym.ts`): price, task counts, grader
//! version, the grader's code fingerprint and any exclusive window come from
//! the program accounts.

use serde_json::{json, Value};

use crate::catalog::Gym;
use crate::devnet_runs::is_live_gym;
use crate::env::is_devnet;
use crate::js::{iso, now_ms};
use crate::solana::{fetch, grader_pda, gym_pda, hex};

const HARDWARE: [&str; 3] = ["none (dev mode)", "Intel TDX", "AMD SEV-SNP"];

/// The Gym as JSON, with its onchain values when it is live on devnet.
/// Any devnet read failure falls back to the catalogue entry.
pub async fn with_onchain_data(gym: &Gym) -> Value {
    let plain = || serde_json::to_value(gym).unwrap_or_default();
    if !is_devnet() || !is_live_gym(&gym.id) {
        return plain();
    }
    let address = gym_pda(&gym.id);
    let Ok(Some(a)) = fetch::<modelmon::Gym>(&address).await else { return plain() };
    let Ok(rec) = fetch::<modelmon::GraderRecord>(&grader_pda(&a.grader)).await else { return plain() };
    let exclusive = a.exclusive_until as f64 > now_ms() as f64 / 1000.0;
    let mut out = plain();
    out["pricePerRep"] = json!(a.price_per_rep as f64 / 1e6);
    out["trainTasks"] = json!(a.train_tasks);
    out["heldOutTasks"] = json!(a.heldout_tasks);
    out["graderVersion"] = json!(format!("sha256:{}", &hex(&a.grader_version)[..12]));
    out["codeHash"] = json!(rec.as_ref().map_or_else(|| "unverified".to_string(), |r| hex(&r.code_hash)[..12].to_string()));
    out["status"] = json!(if exclusive { "exclusive" } else { "open" });
    if exclusive {
        out["exclusiveUntil"] = json!(iso(a.exclusive_until * 1000));
    } else if let Some(o) = out.as_object_mut() {
        o.remove("exclusiveUntil");
    }
    let mut onchain = json!({ "address": address.to_string(), "grader": a.grader.to_string() });
    match &rec {
        None => onchain["hardware"] = json!("unverified"),
        Some(r) => {
            if let Some(h) = HARDWARE.get(r.hardware as usize) {
                onchain["hardware"] = json!(h);
            }
        }
    }
    out["onchain"] = onchain;
    out
}
