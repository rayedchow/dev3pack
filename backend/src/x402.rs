//! x402 for grading calls.
//!
//! Uses x402's HTTP envelope (402 Payment Required with `accepts`, an
//! `X-PAYMENT` request header, an `X-PAYMENT-RESPONSE` response header) with a
//! payment-channel scheme: the payload is a voucher, the trainer's signed
//! running total for an open channel, instead of a per-call onchain transfer.
//! The scheme name "modelmon-channel" is ours; it is not one of x402's standard
//! schemes. Clients without a channel get a 402 telling them how to open one.

use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const X402_VERSION: u64 = 1;
pub const SCHEME: &str = "modelmon-channel";
pub const NETWORK: &str = "solana-devnet";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentRequirements {
    pub scheme: String,
    pub network: String,
    pub max_amount_required: String,
    pub resource: String,
    pub description: String,
    pub mime_type: String,
    pub pay_to: String,
    pub asset: String,
    pub max_timeout_seconds: u64,
    pub extra: Value,
}

impl PaymentRequirements {
    /// USDC base units per rollout, from `extra.pricePerRep`.
    pub fn price_per_rep(&self) -> Option<u64> {
        match &self.extra["pricePerRep"] {
            Value::String(s) => s.parse().ok(),
            Value::Number(n) => n.as_u64(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelPayment {
    pub channel: String,
    /// USDC base units, as a decimal string.
    pub cumulative: String,
    /// Base58 ed25519 signature over the voucher message.
    pub signature: String,
}

impl ChannelPayment {
    pub fn cumulative(&self) -> u64 {
        self.cumulative.trim().parse().unwrap_or(0)
    }
}

/// `402 Payment Required` with the x402 body: `{x402Version, error, accepts: [req]}`.
pub fn payment_required(error: &str, req: &PaymentRequirements) -> Response {
    let body = json!({ "x402Version": X402_VERSION, "error": error, "accepts": [req] });
    (axum::http::StatusCode::PAYMENT_REQUIRED, axum::Json(body)).into_response()
}

/// Prints a JSON value the way a JS template literal would (`undefined` when missing).
fn js_display(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// Parses an `X-PAYMENT` header. `None` when there is no header,
/// `Some(Err(message))` when it is there but unusable.
pub fn parse_payment_header(header: Option<&str>) -> Option<Result<ChannelPayment, String>> {
    let header = header.filter(|h| !h.is_empty())?;
    let not_json = || "X-PAYMENT is not base64-encoded JSON".to_string();
    let parsed = (|| {
        let bytes = B64.decode(header.trim()).map_err(|_| not_json())?;
        let decoded: Value = serde_json::from_slice(&bytes).map_err(|_| not_json())?;
        if decoded.get("x402Version").and_then(Value::as_u64) != Some(X402_VERSION) {
            return Err(format!("Unsupported x402Version {}", js_display(decoded.get("x402Version"))));
        }
        if decoded.get("scheme").and_then(Value::as_str) != Some(SCHEME) {
            return Err(format!("Unsupported scheme {}; use {SCHEME}", js_display(decoded.get("scheme"))));
        }
        if decoded.get("network").and_then(Value::as_str) != Some(NETWORK) {
            return Err(format!("Unsupported network {}; use {NETWORK}", js_display(decoded.get("network"))));
        }
        let p = decoded.get("payload").cloned().unwrap_or(Value::Null);
        let (Some(channel), Some(cumulative), Some(signature)) =
            (p["channel"].as_str(), p["cumulative"].as_str(), p["signature"].as_str())
        else {
            return Err("payload needs channel, cumulative (string, USDC base units) and signature (base58)".into());
        };
        bs58::decode(signature).into_vec().map_err(|_| not_json())?;
        cumulative.trim().parse::<u64>().map_err(|_| not_json())?;
        Ok(ChannelPayment { channel: channel.into(), cumulative: cumulative.into(), signature: signature.into() })
    })();
    Some(parsed)
}

pub fn encode_payment_header(p: &ChannelPayment) -> String {
    let body = json!({ "x402Version": X402_VERSION, "scheme": SCHEME, "network": NETWORK, "payload": p });
    B64.encode(body.to_string())
}

/// `X-PAYMENT-RESPONSE`: `{x402Version, network, ...r}`, base64 JSON.
pub fn encode_payment_response(r: Map<String, Value>) -> String {
    let mut body = Map::new();
    body.insert("x402Version".into(), json!(X402_VERSION));
    body.insert("network".into(), json!(NETWORK));
    body.extend(r);
    B64.encode(Value::Object(body).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payment() -> ChannelPayment {
        ChannelPayment { channel: "Chan1111".into(), cumulative: "16000".into(), signature: "5Ab".into() }
    }

    #[test]
    fn header_roundtrip() {
        let h = encode_payment_header(&payment());
        let decoded: Value = serde_json::from_slice(&B64.decode(&h).unwrap()).unwrap();
        assert_eq!(
            decoded.to_string(),
            r#"{"x402Version":1,"scheme":"modelmon-channel","network":"solana-devnet","payload":{"channel":"Chan1111","cumulative":"16000","signature":"5Ab"}}"#
        );
        assert_eq!(parse_payment_header(Some(&h)), Some(Ok(payment())));
        assert_eq!(payment().cumulative(), 16_000);
    }

    #[test]
    fn header_errors() {
        assert_eq!(parse_payment_header(None), None);
        assert_eq!(parse_payment_header(Some("")), None);
        let err = |v: Value| parse_payment_header(Some(&B64.encode(v.to_string()))).unwrap().unwrap_err();
        assert_eq!(parse_payment_header(Some("%%%")).unwrap().unwrap_err(), "X-PAYMENT is not base64-encoded JSON");
        assert_eq!(err(json!({"x402Version": 2})), "Unsupported x402Version 2");
        assert_eq!(err(json!({})), "Unsupported x402Version undefined");
        assert_eq!(err(json!({"x402Version": 1, "scheme": "exact"})), "Unsupported scheme exact; use modelmon-channel");
        assert_eq!(
            err(json!({"x402Version": 1, "scheme": SCHEME, "network": "solana"})),
            "Unsupported network solana; use solana-devnet"
        );
        assert!(err(json!({"x402Version": 1, "scheme": SCHEME, "network": NETWORK, "payload": {"channel": "x"}}))
            .starts_with("payload needs"));
        let bad_sig = json!({"x402Version": 1, "scheme": SCHEME, "network": NETWORK,
            "payload": {"channel": "x", "cumulative": "1", "signature": "0OIl"}});
        assert_eq!(err(bad_sig), "X-PAYMENT is not base64-encoded JSON");
    }

    #[test]
    fn payment_response() {
        let mut r = Map::new();
        r.insert("success".into(), json!(true));
        r.insert("charged".into(), json!("16000"));
        let decoded = String::from_utf8(B64.decode(encode_payment_response(r)).unwrap()).unwrap();
        assert_eq!(decoded, r#"{"x402Version":1,"network":"solana-devnet","success":true,"charged":"16000"}"#);
    }
}
