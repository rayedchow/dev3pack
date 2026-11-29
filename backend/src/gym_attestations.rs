//! A Gym's sealed-result attestations (`lib/gym-attestations.ts`).
//!
//! Each configured Gym has a dedicated Solana Attestation Service (SAS) schema
//! on the configured cluster (`MODELMON_SOLANA_GYM_SCHEMAS`, a JSON object of
//! Gym id to schema address). Gyms without one show their demo records.

use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::atlas_registry::{demo_gym_attestations, require_atlas_gym};
use crate::http::{ApiError, ApiResult};

/// The Solana Attestation Service program.
const PROGRAM: &str = "22zoJMtdu4tQc2PzL74ZUT7FrwgB1Udec8DdW4yw4BdG";

fn public_key(s: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[1-9A-HJ-NP-Za-km-z]{32,44}$").unwrap()).is_match(s)
}

fn var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

pub async fn gym_attestations(id: &str) -> ApiResult<Value> {
    require_atlas_gym(id)?;
    let schemas: Map<String, Value> = var("MODELMON_SOLANA_GYM_SCHEMAS")
        .map(|raw| serde_json::from_str(&raw).map_err(crate::atlas_registry::internal))
        .transpose()?
        .unwrap_or_default();
    let Some(schema) = schemas.get(id) else { return demo_gym_attestations(id) };
    let network = var("MODELMON_SOLANA_CLUSTER").unwrap_or_else(|| "devnet".into());
    let schema = schema.as_str().filter(|s| public_key(s));
    let (Some(schema), true) = (schema, network == "devnet" || network == "mainnet-beta") else {
        return Err(ApiError::new(503, "Check the gym’s Solana schema and cluster configuration."));
    };
    let unavailable = || ApiError::new(503, "Solana could not return this gym’s attestations. Try again shortly.");
    let url = var("MODELMON_SOLANA_RPC_URL").unwrap_or_else(|| format!("https://api.{network}.solana.com"));
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "getProgramAccounts",
        "params": [
            PROGRAM,
            {
                "commitment": "finalized",
                "encoding": "base64",
                "dataSlice": { "offset": 0, "length": 0 },
                // SAS stores the one-byte attestation discriminator (2), nonce, credential, then schema.
                "filters": [{ "memcmp": { "offset": 0, "bytes": "3" } }, { "memcmp": { "offset": 65, "bytes": schema } }],
            },
        ],
    });
    let res = reqwest::Client::new()
        .post(url)
        .timeout(Duration::from_secs(8))
        .json(&body)
        .send()
        .await
        .map_err(|_| unavailable())?;
    if !res.status().is_success() {
        return Err(unavailable());
    }
    let body: Value = res.json().await.map_err(|_| unavailable())?;
    let rows = body["result"].as_array().ok_or_else(unavailable)?;
    let mut addresses = rows
        .iter()
        .map(|r| r["pubkey"].as_str().filter(|k| public_key(k)).map(String::from))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(unavailable)?;
    addresses.sort();
    let records: Vec<Value> = addresses.into_iter().map(|address| json!({ "address": address })).collect();
    Ok(json!({ "network": network, "schema": schema, "records": records }))
}
