//! A trainer-side client for the x402 grading endpoint.
//!
//! This is what a trainer's RL loop does: ask for grading, get 402 Payment
//! Required, open a payment channel onchain (one deposit = the budget cap),
//! then send every group of rollouts with a signed running-total voucher.
//! Used by the in-app demo runs and by the `trainer` binary; a Python GRPO job
//! does the same steps (see README).

use anchor_client::solana_sdk::pubkey::Pubkey;
use anchor_client::solana_sdk::signature::Keypair;
use anchor_client::solana_sdk::signer::Signer;
use anchor_spl::token::spl_token;
use anyhow::{anyhow, bail};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::events::{emit, Lane, NewEvent};
use crate::solana::{ata, channel_pda, config_pda, deployment, gym_pda, ix, must_send, pubkey, vault_pda};
use crate::voucher::sign_voucher;
use crate::x402::{encode_payment_header, ChannelPayment, PaymentRequirements};

#[derive(Debug, Clone, Deserialize)]
pub struct RolloutReward {
    pub id: String,
    pub status: String,
    #[serde(default)]
    pub reward: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GroupStats {
    pub mean: f64,
    pub std: f64,
    pub all_same: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GradeFlag {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TabSummary {
    pub channel: String,
    pub cumulative: String,
    pub reps: u64,
    pub deposit: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GradeResponse {
    pub rewards: Vec<RolloutReward>,
    pub group_stats: GroupStats,
    pub flags: Vec<GradeFlag>,
    pub tab: TabSummary,
    pub grader_version: String,
}

pub struct TrainerClient {
    pub base_url: String,
    pub wallet: Keypair,
    pub gym_id: String,
    /// USDC base units: the channel deposit.
    pub budget: u64,
    pub label: String,
    pub channel: Option<Pubkey>,
    /// Signature of the open_channel transaction (the deposit).
    pub open_signature: Option<String>,
    pub cumulative: u64,
    pub deposit: u64,
    /// USDC base units per rollout, from the 402 requirements.
    pub price: u64,
    pub grader_version: Option<String>,
    http: reqwest::Client,
}

/// Turns a non-2xx JSON reply into its `error` message.
fn api_error(body: &Value, fallback: String) -> anyhow::Error {
    anyhow!(body["error"].as_str().map(str::to_string).unwrap_or(fallback))
}

impl TrainerClient {
    pub fn new(base_url: &str, wallet: Keypair, gym_id: &str, budget: u64, label: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            wallet,
            gym_id: gym_id.into(),
            budget,
            label: label.into(),
            channel: None,
            open_signature: None,
            cumulative: 0,
            deposit: 0,
            price: 0,
            grader_version: None,
            http: reqwest::Client::new(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1/gyms/{}{path}", self.base_url, self.gym_id)
    }

    /// The training set's public tasks. Also pins the Gym's grader version.
    pub async fn tasks(&mut self) -> anyhow::Result<Vec<Value>> {
        let res = self.http.get(self.url("/tasks")).send().await?;
        let status = res.status();
        let body: Value = res.json().await?;
        if !status.is_success() {
            return Err(api_error(&body, format!("tasks: {}", status.as_u16())));
        }
        self.grader_version = body["grader_version"].as_str().map(str::to_string);
        Ok(body["tasks"].as_array().cloned().unwrap_or_default())
    }

    /// One onchain deposit. The channel's deposit is the most this run can ever spend.
    pub async fn open_channel(&mut self, req: &PaymentRequirements) -> anyhow::Result<String> {
        let d = deployment()?;
        let mint = pubkey(&d.mint)?;
        let gym = gym_pda(&self.gym_id);
        let trainer = self.wallet.pubkey();
        let nonce = chrono::Utc::now().timestamp_millis() as u64;
        let channel = channel_pda(&gym, &trainer, nonce);
        let deposit = self.budget;
        let instruction = ix(
            modelmon::accounts::OpenChannel {
                trainer,
                config: config_pda(),
                gym,
                mint,
                trainer_token: ata(&trainer, &mint),
                channel,
                vault: vault_pda(&channel),
                token_program: spl_token::ID,
                system_program: solana_system_interface::program::ID,
            },
            modelmon::instruction::OpenChannel { nonce, deposit, timeout_secs: 24 * 3600 },
        );
        let sig = must_send(vec![instruction], &[&self.wallet], "open_channel").await?;
        self.open_signature = Some(sig.clone());
        self.channel = Some(channel);
        self.deposit = deposit;
        self.cumulative = 0;
        emit(
            NewEvent::new(
                Lane::Solana,
                "channel.opened",
                format!(
                    "Payment channel opened: {} deposited ${:.2} (the budget cap) in one transaction",
                    self.label,
                    deposit as f64 / 1e6
                ),
            )
            .ok(true)
            .tx(Some(sig.clone()))
            .data(json!({
                "channel": channel.to_string(), "trainer": trainer.to_string(),
                "deposit": deposit.to_string(), "price": req.extra["pricePerRep"],
            })),
        );
        Ok(sig)
    }

    /// The `X-PAYMENT` header for a voucher of `cumulative` on the open channel.
    pub fn payment_header(&self, cumulative: u64) -> anyhow::Result<String> {
        let channel = self.channel.ok_or_else(|| anyhow!("No channel open."))?;
        Ok(encode_payment_header(&ChannelPayment {
            channel: channel.to_string(),
            cumulative: cumulative.to_string(),
            signature: sign_voucher(&self.wallet, &channel, cumulative),
        }))
    }

    /// Sends one group. Handles the 402 → open channel → retry dance on the first call.
    pub async fn grade(&mut self, task_id: &str, outputs: &[String], group_id: &str) -> anyhow::Result<GradeResponse> {
        let mut body = serde_json::Map::new();
        if let Some(v) = &self.grader_version {
            body.insert("grader_version".into(), json!(v));
        }
        body.insert("group_id".into(), json!(group_id));
        body.insert("task_id".into(), json!(task_id));
        body.insert(
            "rollouts".into(),
            json!(outputs
                .iter()
                .enumerate()
                .map(|(i, o)| json!({ "id": format!("r{}", i + 1), "output": o }))
                .collect::<Vec<_>>()),
        );
        let channel_label = self.channel.map(|c| c.to_string()).unwrap_or_else(|| "new".into());
        body.insert("idempotency_key".into(), json!(format!("{channel_label}:{group_id}")));
        let body = Value::Object(body).to_string();

        for _attempt in 0..2 {
            let mut request = self.http.post(self.url("/grade")).header("content-type", "application/json");
            let mut next = self.cumulative;
            if self.channel.is_some() {
                // Price per rep comes from the 402 requirements; the voucher covers everything so far plus this group.
                next = self.cumulative + self.price * outputs.len() as u64;
                request = request.header("X-PAYMENT", self.payment_header(next)?);
            }
            let res = request.body(body.clone()).send().await?;
            let status = res.status();
            let json: Value = res.json().await?;
            if status.as_u16() == 402 && self.channel.is_none() {
                let req: PaymentRequirements = serde_json::from_value(json["accepts"][0].clone())
                    .map_err(|_| api_error(&json, "grade: 402 without payment requirements".into()))?;
                self.price = req.price_per_rep().ok_or_else(|| anyhow!("402 requirements have no pricePerRep"))?;
                emit(
                    NewEvent::new(
                        Lane::Trainer,
                        "x402.challenge",
                        format!(
                            "HTTP 402 Payment Required: ${:.3} per rollout, scheme {} on {}",
                            self.price as f64 / 1e6,
                            req.scheme,
                            req.network
                        ),
                    )
                    .data(json!({ "price": req.extra["pricePerRep"], "payTo": req.pay_to, "asset": req.asset })),
                );
                self.open_channel(&req).await?;
                continue;
            }
            if !status.is_success() {
                return Err(api_error(&json, format!("grade: {}", status.as_u16())));
            }
            self.cumulative = next;
            return Ok(serde_json::from_value(json)?);
        }
        bail!("grade: payment was not accepted")
    }

    /// Asks the grader to close the tab onchain.
    pub async fn settle(&self) -> anyhow::Result<Value> {
        let channel = self.channel.ok_or_else(|| anyhow!("No channel open."))?;
        let res = self.http.post(format!("{}/api/v1/channels/{channel}/settle", self.base_url)).send().await?;
        let status = res.status();
        let json: Value = res.json().await?;
        if !status.is_success() {
            return Err(api_error(&json, format!("settle: {}", status.as_u16())));
        }
        Ok(json)
    }
}
