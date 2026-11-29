//! Opens a payment channel for an external trainer (e.g. the GRPO job on Modal).
//!
//!   cargo run --bin open-channel -- --gym solana-guard --budget 5 --wallet trainer-grpo
//!
//! Funds the trainer wallet from the devnet faucet, deposits `budget` test
//! USDC into a new channel (the hard budget cap) and prints the channel. The
//! trainer then signs one voucher per graded group with its own key.

use anchor_client::solana_sdk::signer::Signer;
use anchor_spl::token::spl_token;
use modelmon_backend::enclave::grader::js_number;
use modelmon_backend::env::explorer_tx;
use modelmon_backend::faucet::fund_wallet;
use modelmon_backend::files::wallet_keypair;
use modelmon_backend::solana::{ata, channel_pda, config_pda, deployment, gym_pda, ix, must_send, pubkey, vault_pda};

fn arg(name: &str, fallback: &str) -> String {
    let args: Vec<String> = std::env::args().collect();
    match args.iter().position(|a| a == &format!("--{name}")) {
        Some(i) => args.get(i + 1).cloned().unwrap_or_default(),
        None => fallback.into(),
    }
}

async fn run() -> anyhow::Result<()> {
    let gym_id = arg("gym", "solana-guard");
    let budget: f64 = arg("budget", "5").parse().unwrap_or(f64::NAN);
    let wallet_name = arg("wallet", "trainer-grpo");
    let d = deployment()?;
    if !d.gyms.contains_key(&gym_id) {
        anyhow::bail!("{gym_id} is not listed on devnet. Run cargo run --bin setup-devnet.");
    }
    let wallet = wallet_keypair(&wallet_name)?;
    fund_wallet(&wallet.pubkey(), Some(0.01), Some(budget)).await?;
    let gym = gym_pda(&gym_id);
    let nonce = chrono::Utc::now().timestamp_millis() as u64;
    let trainer = wallet.pubkey();
    let channel = channel_pda(&gym, &trainer, nonce);
    let mint = pubkey(&d.mint)?;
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
        modelmon::instruction::OpenChannel { nonce, deposit: (budget * 1e6).round() as u64, timeout_secs: 24 * 3600 },
    );
    let sig = must_send(vec![instruction], &[&wallet], "open_channel").await?;
    let out = serde_json::json!({
        "gym": gym_id,
        "trainer": trainer.to_string(),
        "wallet": wallet_name,
        "channel": channel.to_string(),
        "deposit": js_number(budget),
        "tx": explorer_tx(&sig),
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("✗ {err}");
        std::process::exit(1);
    }
}
