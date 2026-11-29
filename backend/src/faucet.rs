//! Devnet faucet for the demo's test USDC.
//!
//! The demo uses its own 6-decimal test token ("dUSDC"), minted by the admin,
//! so runs don't depend on Circle's devnet faucet. Swap the mint in
//! `.modelmon/devnet.json` for Circle's devnet USDC to use the real thing.

use anchor_client::solana_sdk::commitment_config::CommitmentConfig;
use anchor_client::solana_sdk::native_token::LAMPORTS_PER_SOL;
use anchor_client::solana_sdk::pubkey::Pubkey;
use anchor_client::solana_sdk::signer::Signer;
use anchor_spl::associated_token::spl_associated_token_account::instruction::create_associated_token_account_idempotent;
use anchor_spl::token::spl_token;

use crate::events::{emit, Lane, NewEvent};
use crate::solana::{admin, ata, deployment, must_send, pubkey, rpc};

/// Tops `owner` up to `sol` SOL (if given), makes sure it has a test-USDC
/// account, and mints `usdc` test USDC into it (if given). Returns the signature.
pub async fn fund_wallet(owner: &Pubkey, sol: Option<f64>, usdc: Option<f64>) -> anyhow::Result<String> {
    let d = deployment()?;
    let mint = pubkey(&d.mint)?;
    let a = admin()?;
    let mut ixs = Vec::new();
    if let Some(sol) = sol.filter(|s| *s > 0.0) {
        let have = rpc().get_balance_with_commitment(owner, CommitmentConfig::confirmed()).await?.value;
        let want = (sol * LAMPORTS_PER_SOL as f64).round() as u64;
        if have < want {
            ixs.push(solana_system_interface::instruction::transfer(&a.pubkey(), owner, want - have));
        }
    }
    let token_acct = ata(owner, &mint);
    ixs.push(create_associated_token_account_idempotent(&a.pubkey(), owner, &mint, &spl_token::ID));
    let usdc = usdc.filter(|u| *u > 0.0);
    if let Some(usdc) = usdc {
        let amount = (usdc * 1e6).round() as u64;
        ixs.push(spl_token::instruction::mint_to(&spl_token::ID, &mint, &token_acct, &a.pubkey(), &[], amount)?);
    }
    let sig = must_send(ixs, &[&a], "fund wallet").await?;
    if let Some(usdc) = usdc {
        let o = owner.to_string();
        emit(
            NewEvent::new(Lane::Solana, "faucet", format!("Faucet: minted ${usdc:.2} test USDC to {}…", &o[..6]))
                .ok(true)
                .tx(Some(sig.clone())),
        );
    }
    Ok(sig)
}

/// The owner's test-USDC balance, in dollars (0 when it has no token account).
pub async fn usdc_balance(owner: &Pubkey) -> anyhow::Result<f64> {
    let d = deployment()?;
    let account = ata(owner, &pubkey(&d.mint)?);
    match rpc().get_token_account_balance_with_commitment(&account, CommitmentConfig::confirmed()).await {
        Ok(bal) => Ok(bal.value.amount.parse::<f64>().unwrap_or(0.0) / 1e6),
        Err(_) => Ok(0.0),
    }
}
