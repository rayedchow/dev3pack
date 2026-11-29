//! Sets up Modélmon on devnet, end to end. Run with the server running:
//!
//!   cargo run --bin modelmon-server      # in one terminal
//!   cargo run --bin setup-devnet         # in another
//!
//! Steps (each is skipped if already done):
//!  1. Test USDC mint (admin is mint authority) and the platform treasury.
//!  2. Program config: attestation authority, approved-code timelock, devnet
//!     allowance for graders without hardware reports.
//!  3. Approve the running grader's code hash: propose, wait out the timelock,
//!     activate. The hash is public onchain the whole time.
//!  4. Ask the grader to attest; the authority writes its grader record.
//!  5. Gym Leader and contributor wallets.
//!  6. Seal each Gym: generate tasks, encrypt them to the grader key READ FROM
//!     THE ONCHAIN RECORD (not from our server), upload, then list the Gym with
//!     a create_gym transaction the grader co-signs.

use std::time::Duration;

use anchor_client::solana_sdk::commitment_config::CommitmentConfig;
use anchor_client::solana_sdk::program_pack::Pack;
use anchor_client::solana_sdk::pubkey::Pubkey;
use anchor_client::solana_sdk::signature::Keypair;
use anchor_client::solana_sdk::signer::Signer;
use anchor_client::solana_sdk::transaction::Transaction;
use anchor_spl::associated_token::spl_associated_token_account::instruction::create_associated_token_account_idempotent;
use anchor_spl::token::spl_token;
use anyhow::{anyhow, bail};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use modelmon_backend::enclave::grader::seal_bundle;
use modelmon_backend::env::{env, explorer_address, explorer_tx};
use modelmon_backend::files::wallet_keypair;
use modelmon_backend::gyms::gym_modules;
use modelmon_backend::solana::{
    admin, ata, bytes32, config_pda, fetch, grader_pda, gym_pda, hex, ix, maybe_deployment, must_send, pubkey, rpc,
    save_deployment, Deployment, GymDeployment,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

const SPLIT: (u16, u16, u16) = (7000, 2000, 1000);

fn timelock_seconds() -> i64 {
    std::env::var("MODELMON_TIMELOCK").ok().and_then(|v| v.parse().ok()).unwrap_or(20)
}

fn log(s: &str) {
    println!("• {s}");
}

/// Calls this server's API (the grader), turning failures into readable errors.
async fn api<T: DeserializeOwned>(path: &str, body: Option<&Value>) -> anyhow::Result<T> {
    let url = format!("{}{path}", env().public_url);
    let http = reqwest::Client::new();
    let req = match body {
        Some(b) => http.post(&url).json(b),
        None => http.get(&url),
    };
    let res = req.send().await.map_err(|err| {
        anyhow!("Could not reach {url} ({err}). Is the server running? cargo run --bin modelmon-server")
    })?;
    let status = res.status();
    let json: Value = res.json().await.unwrap_or(Value::Object(Default::default()));
    if !status.is_success() {
        let msg = json["error"].as_str().map(str::to_string).unwrap_or_else(|| status.as_u16().to_string());
        bail!("{path}: {msg}");
    }
    Ok(serde_json::from_value(json)?)
}

async fn balance(key: &Pubkey) -> anyhow::Result<u64> {
    Ok(rpc().get_balance_with_commitment(key, CommitmentConfig::confirmed()).await?.value)
}

async fn account_exists(key: &Pubkey) -> anyhow::Result<bool> {
    Ok(rpc().get_account_with_commitment(key, CommitmentConfig::confirmed()).await?.value.is_some())
}

/// A new 6-decimal mint with `authority` as mint authority (`createMint`).
async fn create_mint(authority: &Keypair) -> anyhow::Result<Pubkey> {
    let mint = Keypair::new();
    let space = spl_token::state::Mint::LEN;
    let rent = rpc().get_minimum_balance_for_rent_exemption(space).await?;
    let ixs = vec![
        solana_system_interface::instruction::create_account(
            &authority.pubkey(),
            &mint.pubkey(),
            rent,
            space as u64,
            &spl_token::ID,
        ),
        spl_token::instruction::initialize_mint2(&spl_token::ID, &mint.pubkey(), &authority.pubkey(), None, 6)?,
    ];
    must_send(ixs, &[authority, &mint], "create mint").await?;
    Ok(mint.pubkey())
}

/// The owner's associated token account, created if missing (`getOrCreateAssociatedTokenAccount`).
async fn ensure_ata(payer: &Keypair, mint: &Pubkey, owner: &Pubkey) -> anyhow::Result<Pubkey> {
    let address = ata(owner, mint);
    if !account_exists(&address).await? {
        let create = create_associated_token_account_idempotent(&payer.pubkey(), owner, mint, &spl_token::ID);
        must_send(vec![create], &[payer], "create token account").await?;
    }
    Ok(address)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraderInfo {
    grader: String,
    code_hash: String,
    hardware: String,
}

#[derive(serde::Deserialize)]
struct Reg {
    ok: bool,
    already: Option<bool>,
    signature: Option<String>,
    error: Option<String>,
    verification: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sealed {
    grader_version: String,
    train_tasks: u16,
    heldout_tasks: u16,
}

async fn run() -> anyhow::Result<()> {
    let a = admin()?;
    let redacted = regex::Regex::new(r"api-key=.*")?.replace(&env().rpc_url, "api-key=…").to_string();
    log(&format!("RPC: {redacted}"));
    log(&format!("Admin: {} ({:.3} SOL on devnet)", a.pubkey(), balance(&a.pubkey()).await? as f64 / 1e9));

    let mut d = maybe_deployment().unwrap_or_else(|| Deployment {
        program_id: env().program_id.clone(),
        mint: String::new(),
        treasury: String::new(),
        admin: a.pubkey().to_string(),
        gyms: Default::default(),
    });

    // 1. Mint and treasury.
    let mint_ok = match pubkey(&d.mint) {
        Ok(m) => account_exists(&m).await?,
        Err(_) => false,
    };
    if !mint_ok {
        d.mint = create_mint(&a).await?.to_string();
        log(&format!("Created test USDC mint {}", d.mint));
    }
    let mint = pubkey(&d.mint)?;
    let treasury = ensure_ata(&a, &mint, &a.pubkey()).await?;
    d.treasury = treasury.to_string();
    save_deployment(&d)?;

    // 2. Config.
    let mut cfg = fetch::<modelmon::Config>(&config_pda()).await?;
    if cfg.is_none() {
        let init = ix(
            modelmon::accounts::Initialize {
                admin: a.pubkey(),
                config: config_pda(),
                mint,
                treasury,
                system_program: solana_system_interface::program::ID,
            },
            modelmon::instruction::Initialize {
                attestation_authority: a.pubkey(),
                timelock_secs: timelock_seconds(),
                allow_unattested: true,
            },
        );
        log(&format!("Initialized config: {}", explorer_tx(&must_send(vec![init], &[&a], "initialize").await?)));
        cfg = fetch::<modelmon::Config>(&config_pda()).await?;
    }
    let mut cfg = cfg.ok_or_else(|| anyhow!("config account missing after initialize"))?;

    // 3. Approve the grader's code hash (with timelock).
    let info: GraderInfo = api("/api/v1/enclave", None).await?;
    log(&format!(
        "Grader {}, code {}…, hardware {}",
        info.grader,
        &info.code_hash[..info.code_hash.len().min(16)],
        info.hardware
    ));
    if !cfg.approved.iter().any(|h| hex(h) == info.code_hash) {
        if !(cfg.has_pending && hex(&cfg.pending_hash) == info.code_hash) {
            let propose = ix(
                modelmon::accounts::AdminOnly { admin: a.pubkey(), config: config_pda() },
                modelmon::instruction::ProposeCodeHash { code_hash: bytes32(&info.code_hash)? },
            );
            let sig = must_send(vec![propose], &[&a], "propose_code_hash").await?;
            log(&format!("Proposed code hash (public from now on): {}", explorer_tx(&sig)));
            cfg = fetch::<modelmon::Config>(&config_pda()).await?.ok_or_else(|| anyhow!("config account missing"))?;
        }
        let wait_ms = cfg.pending_effective_at * 1000 - chrono::Utc::now().timestamp_millis() + 3000;
        if wait_ms > 0 {
            log(&format!("Waiting {}s for the timelock…", (wait_ms + 999) / 1000));
            tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
        }
        let activate =
            ix(modelmon::accounts::Activate { config: config_pda() }, modelmon::instruction::ActivateCodeHash {});
        log(&format!(
            "Activated code hash: {}",
            explorer_tx(&must_send(vec![activate], &[&a], "activate_code_hash").await?)
        ));
    } else {
        log("Grader code hash already approved");
    }

    // 4. Attest and register.
    let reg: Reg = api("/api/v1/enclave/attest", Some(&serde_json::json!({}))).await?;
    if !reg.ok {
        bail!("Grader registration failed: {}", reg.error.unwrap_or_else(|| "undefined".into()));
    }
    if reg.already == Some(true) {
        log("Grader record already live");
    } else {
        log(&format!(
            "Grader record written: {} ({})",
            explorer_tx(&reg.signature.unwrap_or_default()),
            reg.verification.unwrap_or_default()
        ));
    }

    // 5. Wallets.
    let leader = wallet_keypair("gym-leader-kestrel")?;
    let contributors = wallet_keypair("gym-contributors")?;
    for w in [&leader, &contributors] {
        if balance(&w.pubkey()).await? < 5_000_000 {
            let top_up = solana_system_interface::instruction::transfer(&a.pubkey(), &w.pubkey(), 10_000_000);
            must_send(vec![top_up], &[&a], "fund wallet").await?;
        }
    }
    let leader_token = ensure_ata(&a, &mint, &leader.pubkey()).await?;
    let contributor_token = ensure_ata(&a, &mint, &contributors.pubkey()).await?;

    // 6. Seal and list each Gym this grader has a checker for.
    let grader = pubkey(&info.grader)?;
    let record = fetch::<modelmon::GraderRecord>(&grader_pda(&grader))
        .await?
        .ok_or_else(|| anyhow!("Account does not exist {}", grader_pda(&grader)))?;
    let enc_key = record.enc_key;
    for module in gym_modules() {
        let gym_id = module.id;
        if fetch::<modelmon::Gym>(&gym_pda(gym_id)).await?.is_some() {
            log(&format!("Gym {gym_id} already listed at {}", gym_pda(gym_id)));
            continue;
        }
        let short_key: String = bs58::encode(enc_key).into_string().chars().take(8).collect();
        log(&format!(
            "Encrypting {gym_id} to the grader key from its onchain record ({short_key}…), not from our server"
        ));
        let tasks = (module.generate)();
        let envelope = serde_json::to_value(seal_bundle(&enc_key, gym_id, &tasks))?;
        let sealed: Sealed = api("/api/v1/enclave/seal", Some(&envelope)).await?;
        log(&format!(
            "Sealed {gym_id}: {} training, {} held out, grader version {}…",
            sealed.train_tasks,
            sealed.heldout_tasks,
            &sealed.grader_version[..sealed.grader_version.len().min(16)]
        ));

        let create = ix(
            modelmon::accounts::CreateGym {
                leader: leader.pubkey(),
                grader,
                config: config_pda(),
                grader_record: grader_pda(&grader),
                gym: gym_pda(gym_id),
                leader_token,
                contributor_token,
                system_program: solana_system_interface::program::ID,
            },
            modelmon::instruction::CreateGym {
                gym_id: gym_id.to_string(),
                price_per_rep: module.price_per_rep,
                leader_bps: SPLIT.0,
                contributor_bps: SPLIT.1,
                platform_bps: SPLIT.2,
                grader_version: bytes32(&sealed.grader_version)?,
                train_tasks: sealed.train_tasks,
                heldout_tasks: sealed.heldout_tasks,
            },
        );
        let blockhash = rpc().get_latest_blockhash().await?;
        let mut tx = Transaction::new_with_payer(&[create], Some(&leader.pubkey()));
        tx.message.recent_blockhash = blockhash;
        let unsigned = B64.encode(bincode::serialize(&tx)?);
        let cosign: Value =
            api("/api/v1/enclave/cosign", Some(&serde_json::json!({ "transaction": unsigned }))).await?;
        let cosigned = B64.decode(cosign["transaction"].as_str().unwrap_or_default())?;
        let mut cosigned: Transaction = bincode::deserialize(&cosigned)?;
        cosigned.try_partial_sign(&[&leader], blockhash)?;
        let sig = rpc().send_and_confirm_transaction(&cosigned).await.map_err(|err| {
            anyhow!("create_gym failed: {err} ({})", explorer_tx(&cosigned.signatures[0].to_string()))
        })?;
        log(&format!("{gym_id} listed, co-signed by the verified grader: {}", explorer_tx(&sig.to_string())));
        d.gyms.insert(
            gym_id.to_string(),
            GymDeployment {
                address: gym_pda(gym_id).to_string(),
                leader: leader.pubkey().to_string(),
                contributor: contributors.pubkey().to_string(),
                grader_version: sealed.grader_version,
            },
        );
        save_deployment(&d)?;
    }
    save_deployment(&d)?;

    println!("\nDevnet is ready.");
    println!("  Program   {}", explorer_address(&env().program_id));
    for id in d.gyms.keys() {
        println!("  Gym       {id}: {}", explorer_address(&gym_pda(id).to_string()));
    }
    println!("  Grader    {}", explorer_address(&grader_pda(&grader).to_string()));
    println!("  Mint      {}", explorer_address(&d.mint));
    println!("\nNext: cargo run --bin trainer   (a trainer that pays per rep over x402)");
    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("\n✗ {err}");
        std::process::exit(1);
    }
}
