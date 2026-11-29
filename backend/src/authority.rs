//! The attestation authority: the stand-in for Solana Confidential Compute.
//!
//! SCC verifies a TEE's hardware report onchain and writes a public record
//! (key, hardware type, expiry). Its devnet program ID and record layout were
//! not public when this was built, so this module does the same job off-chain
//! and writes the record through `register_grader`, signed by the config's
//! attestation authority. The program itself still enforces the parts that
//! matter: the code hash must be on the approved list, the report slot must be
//! fresh, and the record expires. Switching to SCC means reading its record
//! instead; the GraderRecord fields were chosen to match.
//!
//! What is checked here today:
//! - TDX: the quote's report_data starts with sha256(signKey || encKey || slot),
//!   so the keys were created inside the machine that produced the quote.
//!   The quote's Intel signature chain is NOT verified here (that is exactly
//!   what SCC does onchain); this is stated in the record's `verification` note.
//! - dev: there is no report. Allowed only when the onchain config says
//!   `allow_unattested` (devnet), and the record says hardware = none.

use anchor_client::solana_sdk::pubkey::Pubkey;
use anchor_client::solana_sdk::signer::Signer;
use serde::Serialize;
use serde_json::json;

use crate::enclave::identity::{Hardware, HardwareReport};
use crate::events::{emit, Lane, NewEvent};
use crate::solana::{admin, bytes32, config_pda, grader_pda, ix, send, SendOpts};

/// Records last a day; graders re-attest before expiry.
const RECORD_TTL_SECONDS: i64 = 24 * 3600;

/// TDX quote v4: 48-byte header, then a 584-byte TD report whose last 64 bytes are report_data.
const TD_REPORT_DATA: std::ops::Range<usize> = (48 + 520)..(48 + 584);

/// The quote's report_data field (empty or short if the quote is truncated).
pub fn tdx_report_data(quote_hex: &str) -> Vec<u8> {
    let q = hex::decode(quote_hex.trim_start_matches("0x")).unwrap_or_default();
    let start = TD_REPORT_DATA.start.min(q.len());
    let end = TD_REPORT_DATA.end.min(q.len());
    q[start..end].to_vec()
}

/// Does the quote's report_data start with `expected_hex` (sha256(signKey || encKey || slot))?
pub fn quote_binds(quote_hex: &str, expected_hex: &str) -> bool {
    let rd = tdx_report_data(quote_hex);
    hex::encode(&rd[..rd.len().min(32)]) == expected_hex
}

/// The outcome of `ensure_registered`: either the record was already current
/// (`already`), or a registration was attempted (`verification`, maybe `signature`).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub already: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<String>,
    pub expires_at: i64,
}

impl Registration {
    fn refused(error: &str, verification: &str) -> Self {
        Self { ok: false, error: Some(error.into()), verification: Some(verification.into()), ..Default::default() }
    }
}

pub struct RegisterInput<'a> {
    pub grader: Pubkey,
    pub enc_key: [u8; 32],
    pub code_hash: &'a str,
    pub report: &'a HardwareReport,
}

/// Checks the hardware report and has the attestation authority write the grader record.
pub async fn register_grader(input: RegisterInput<'_>) -> anyhow::Result<Registration> {
    let RegisterInput { grader, enc_key, code_hash, report } = input;
    let verification = match report.hardware {
        Hardware::Tdx => {
            let Some(quote) = &report.quote else {
                return Ok(Registration::refused("TDX report has no quote", "missing quote"));
            };
            if !quote_binds(quote, &report.report_data) {
                return Ok(Registration::refused("Quote's report_data does not bind these keys", "binding failed"));
            }
            "TDX quote binds keys and slot; Intel signature chain not verified off-chain (SCC verifies it onchain)"
        }
        Hardware::None => {
            "No TEE (dev mode): no hardware report. Accepted only because devnet config allows unattested graders"
        }
    }
    .to_string();

    let expires_at = chrono::Utc::now().timestamp() + RECORD_TTL_SECONDS;
    let g = grader.to_string();
    emit(
        NewEvent::new(
            Lane::Solana,
            "scc.check",
            format!(
                "Attestation check for grader {}…: code {}…, hardware {}",
                &g[..6],
                &code_hash[..code_hash.len().min(8)],
                report.hardware.as_str()
            ),
        )
        .data(json!({
            "grader": g, "codeHash": code_hash, "hardware": report.hardware.as_str(),
            "reportSlot": report.report_slot, "verification": verification,
        })),
    );
    let a = admin()?;
    let instruction = ix(
        modelmon::accounts::RegisterGrader {
            attestation_authority: a.pubkey(),
            config: config_pda(),
            grader_record: grader_pda(&grader),
            system_program: solana_system_interface::program::ID,
        },
        modelmon::instruction::RegisterGrader {
            grader,
            enc_key,
            code_hash: bytes32(code_hash)?,
            hardware: report.hardware.code(),
            report_slot: report.report_slot,
            expires_at,
        },
    );
    // land_failures: a refused registration (unapproved code) lands onchain so anyone can see the refusal.
    let sent = send(vec![instruction], &[&a], SendOpts { land_failures: true, fee_payer: None }).await;
    let text = if sent.ok {
        let until = chrono::DateTime::from_timestamp(expires_at, 0).unwrap_or_default();
        format!(
            "Grader record written: {}… is verified until {}",
            &g[..6],
            until.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        )
    } else {
        format!("Grader record refused: {}", sent.error.clone().unwrap_or_default())
    };
    emit(
        NewEvent::new(Lane::Solana, if sent.ok { "scc.record" } else { "scc.rejected" }, text)
            .ok(sent.ok)
            .tx(sent.signature.clone())
            .data(json!({ "grader": g, "codeHash": code_hash })),
    );
    Ok(Registration {
        ok: sent.ok,
        already: None,
        signature: sent.signature,
        error: if sent.ok { None } else { sent.error },
        verification: Some(verification),
        expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_data_offsets() {
        let mut quote = vec![0u8; 48 + 584 + 100];
        let expected: Vec<u8> = (0..32).collect();
        quote[568..600].copy_from_slice(&expected);
        let q = hex::encode(&quote);
        assert_eq!(tdx_report_data(&q).len(), 64);
        assert!(quote_binds(&q, &hex::encode(&expected)));
        assert!(quote_binds(&format!("0x{q}"), &hex::encode(&expected)));
        assert!(!quote_binds(&q, &hex::encode([1u8; 32])));
        assert!(!quote_binds(&hex::encode(&quote[..300]), &hex::encode(&expected)));
    }
}
