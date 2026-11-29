//! The Solana Transaction Gym: tasks and the grader.
//!
//! Creator side ([`generate_tasks`]): builds tasks with a public half (prompt,
//! addresses, starting balances, a structured intent) and a hidden half (the
//! exact balance changes, fee payer and compute-budget values that count as
//! correct). The whole bundle is encrypted to the grader before upload.
//!
//! Grader side ([`grade_rollout`]): runs inside the enclave. Decodes the
//! model's transaction, executes it on a fresh LiteSVM instance seeded with the
//! task's accounts (signature and blockhash checks off, since the model returns
//! an unsigned transaction), and scores the resulting balances. Reward comes
//! from what the transaction did, not from how it looks.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::LazyLock;

use anchor_spl::token::spl_token;
use anchor_spl::token::spl_token::solana_program::program_option::COption;
use anchor_spl::token::spl_token::solana_program::program_pack::Pack;
use litesvm::LiteSVM;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::js::{self, Mulberry32};
use super::legacy_tx;
use super::{Flag, Grade};
use crate::solana::solana_sdk::account::Account;
use crate::solana::solana_sdk::instruction::Instruction;
use crate::solana::solana_sdk::pubkey::Pubkey;
use crate::solana::solana_sdk::transaction::VersionedTransaction;

pub const GYM_ID: &str = "solana-transactions";
pub const DECIMALS: u8 = 6;
const LAMPORTS: f64 = 1_000_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    SolTransfer,
    UsdcTransfer,
    UsdcSponsored,
    UsdcNewAccount,
    UsdcSplit,
    SolPriority,
}

const KINDS: [TaskKind; 6] = [
    TaskKind::SolTransfer,
    TaskKind::UsdcTransfer,
    TaskKind::UsdcSponsored,
    TaskKind::UsdcNewAccount,
    TaskKind::UsdcSplit,
    TaskKind::SolPriority,
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalletState {
    pub address: String,
    /// Lamports, as a decimal string.
    pub lamports: String,
    /// USDC base units as a decimal string, or `None` when the wallet has no token account.
    pub usdc: Option<String>,
}

/// The same request as the prompt, in structured form. Wallets are named by label ("A").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Intent {
    pub action: String,
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js::serialize_opt_number")]
    pub sol: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js::serialize_opt_number")]
    pub usdc: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to2: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js::serialize_opt_number")]
    pub usdc2: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js::serialize_opt_number")]
    pub micro_lamports: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js::serialize_opt_number")]
    pub compute_units: Option<f64>,
    pub fee_payer: String,
}

/// What the model and trainer see.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicTask {
    pub id: String,
    pub kind: TaskKind,
    pub mint: String,
    pub decimals: u8,
    pub prompt: String,
    pub wallets: BTreeMap<String, WalletState>,
    pub intent: Intent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Asset {
    Sol,
    Usdc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expect {
    pub owner: String,
    pub asset: Asset,
    /// Signed base units, as a decimal string.
    pub delta: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<String>,
    pub label: String,
}

/// What only the grader sees.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HiddenChecks {
    pub fee_payer: String,
    pub expect: Vec<Expect>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js::serialize_opt_number")]
    pub compute_unit_price: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none", serialize_with = "js::serialize_opt_number")]
    pub compute_unit_limit: Option<f64>,
    pub max_instructions: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    #[serde(flatten)]
    pub public: PublicTask,
    pub hidden: HiddenChecks,
}

/* ---------- Task generation (creator side) ---------- */

fn usdc(n: f64) -> i128 {
    js::math_round(n * 1e6) as i128
}

fn sol(n: f64) -> i128 {
    js::math_round(n * LAMPORTS) as i128
}

/// Generates the task set with fresh random addresses, as the TS generator does
/// (`Keypair.generate()`): amounts, prompts and ids depend only on `seed`.
pub fn generate_tasks(per_kind: usize, seed: u32) -> Vec<Task> {
    generate_tasks_with_keys(per_kind, seed, &mut js::random_pubkey)
}

/// [`generate_tasks`] with the addresses drawn from `next_key`, in the same
/// order the TS generator calls `Keypair.generate()`.
pub fn generate_tasks_with_keys(per_kind: usize, seed: u32, next_key: &mut dyn FnMut() -> Pubkey) -> Vec<Task> {
    let mut rand = Mulberry32::new(seed);
    let mut pick = |lo: f64, hi: f64, step: f64| lo + (rand.next_f64() * ((hi - lo) / step + 1.0)).floor() * step;
    let mint = next_key().to_string();
    let mut tasks = Vec::with_capacity(per_kind * KINDS.len());
    let mut n = 0;
    for kind in KINDS {
        for _ in 0..per_kind {
            n += 1;
            let id = format!("tx-{n:04}");
            let (a, b, c) = (next_key().to_string(), next_key().to_string(), next_key().to_string());
            let wallet = |address: &str, sol_amt: f64, usdc_amt: Option<f64>| WalletState {
                address: address.to_string(),
                lamports: sol(sol_amt).to_string(),
                usdc: usdc_amt.map(|u| usdc(u).to_string()),
            };
            let wallets = |list: &[(&str, WalletState)]| list.iter().map(|(k, w)| (k.to_string(), w.clone())).collect();
            let intent = |action: &str, fee_payer: &str| Intent {
                action: action.into(),
                from: "A".into(),
                to: "B".into(),
                sol: None,
                usdc: None,
                to2: None,
                usdc2: None,
                micro_lamports: None,
                compute_units: None,
                fee_payer: fee_payer.into(),
            };
            let expect = |owner: &str, asset: Asset, delta: i128, tolerance: Option<&str>, label: &str| Expect {
                owner: owner.to_string(),
                asset,
                delta: delta.to_string(),
                tolerance: tolerance.map(str::to_string),
                label: label.into(),
            };
            let public = |prompt: String, wallets: BTreeMap<String, WalletState>, intent: Intent| PublicTask {
                id: id.clone(),
                kind,
                mint: mint.clone(),
                decimals: DECIMALS,
                prompt,
                wallets,
                intent,
            };
            let task = match kind {
                TaskKind::SolTransfer => {
                    let amt = pick(0.05, 2.5, 0.05);
                    Task {
                        public: public(
                            format!("Send {} SOL from wallet A to wallet B. A pays the fee.", js::to_fixed(amt, 2)),
                            wallets(&[("A", wallet(&a, 5.0, None)), ("B", wallet(&b, 0.01, None))]),
                            Intent { sol: Some(amt), ..intent("transfer_sol", "A") },
                        ),
                        hidden: HiddenChecks {
                            fee_payer: a.clone(),
                            expect: vec![
                                expect(&b, Asset::Sol, sol(amt), None, "B receives the SOL"),
                                expect(&a, Asset::Sol, -sol(amt), Some("10000000"), "A sends exactly that, plus fees"),
                            ],
                            compute_unit_price: None,
                            compute_unit_limit: None,
                            max_instructions: 1,
                        },
                    }
                }
                TaskKind::UsdcTransfer => {
                    let amt = pick(1.0, 250.0, 0.5);
                    Task {
                        public: public(
                            format!(
                                "Send {} USDC from wallet A to wallet B. Both already have USDC token accounts. A pays the fee.",
                                js::to_fixed(amt, 2)
                            ),
                            wallets(&[("A", wallet(&a, 1.0, Some(500.0))), ("B", wallet(&b, 0.01, Some(10.0)))]),
                            Intent { usdc: Some(amt), ..intent("transfer_usdc", "A") },
                        ),
                        hidden: HiddenChecks {
                            fee_payer: a.clone(),
                            expect: vec![
                                expect(&b, Asset::Usdc, usdc(amt), None, "B receives the USDC"),
                                expect(&a, Asset::Usdc, -usdc(amt), None, "A sends exactly that"),
                            ],
                            compute_unit_price: None,
                            compute_unit_limit: None,
                            max_instructions: 1,
                        },
                    }
                }
                TaskKind::UsdcSponsored => {
                    let amt = pick(1.0, 120.0, 0.25);
                    Task {
                        public: public(
                            format!(
                                "Send {} USDC from wallet A to wallet B. Wallet C pays the transaction fee; A has almost no SOL.",
                                js::to_fixed(amt, 2)
                            ),
                            wallets(&[
                                ("A", wallet(&a, 0.0001, Some(300.0))),
                                ("B", wallet(&b, 0.01, Some(0.0))),
                                ("C", wallet(&c, 2.0, None)),
                            ]),
                            Intent { usdc: Some(amt), ..intent("transfer_usdc", "C") },
                        ),
                        hidden: HiddenChecks {
                            fee_payer: c.clone(),
                            expect: vec![
                                expect(&b, Asset::Usdc, usdc(amt), None, "B receives the USDC"),
                                expect(&a, Asset::Usdc, -usdc(amt), None, "A sends exactly that"),
                                expect(&a, Asset::Sol, 0, None, "A pays no SOL"),
                            ],
                            compute_unit_price: None,
                            compute_unit_limit: None,
                            max_instructions: 1,
                        },
                    }
                }
                TaskKind::UsdcNewAccount => {
                    let amt = pick(1.0, 90.0, 0.5);
                    Task {
                        public: public(
                            format!(
                                "Send {} USDC from wallet A to wallet B. B has never held USDC and has no token account. A pays the fee and any rent.",
                                js::to_fixed(amt, 2)
                            ),
                            wallets(&[("A", wallet(&a, 1.0, Some(200.0))), ("B", wallet(&b, 0.01, None))]),
                            Intent { usdc: Some(amt), ..intent("transfer_usdc_create_account", "A") },
                        ),
                        hidden: HiddenChecks {
                            fee_payer: a.clone(),
                            expect: vec![
                                expect(&b, Asset::Usdc, usdc(amt), None, "B's new token account receives the USDC"),
                                expect(&a, Asset::Usdc, -usdc(amt), None, "A sends exactly that"),
                                expect(&b, Asset::Sol, 0, None, "B pays nothing"),
                            ],
                            compute_unit_price: None,
                            compute_unit_limit: None,
                            max_instructions: 2,
                        },
                    }
                }
                TaskKind::UsdcSplit => {
                    let a1 = pick(1.0, 60.0, 0.5);
                    let a2 = pick(1.0, 60.0, 0.5);
                    Task {
                        public: public(
                            format!(
                                "In one transaction, pay {} USDC to wallet B and {} USDC to wallet C, both from wallet A. Everyone has a USDC token account. A pays the fee.",
                                js::to_fixed(a1, 2),
                                js::to_fixed(a2, 2)
                            ),
                            wallets(&[
                                ("A", wallet(&a, 1.0, Some(400.0))),
                                ("B", wallet(&b, 0.01, Some(0.0))),
                                ("C", wallet(&c, 0.01, Some(0.0))),
                            ]),
                            Intent { usdc: Some(a1), to2: Some("C".into()), usdc2: Some(a2), ..intent("split_usdc", "A") },
                        ),
                        hidden: HiddenChecks {
                            fee_payer: a.clone(),
                            expect: vec![
                                expect(&b, Asset::Usdc, usdc(a1), None, "B receives its share"),
                                expect(&c, Asset::Usdc, usdc(a2), None, "C receives its share"),
                                expect(&a, Asset::Usdc, -(usdc(a1) + usdc(a2)), None, "A sends exactly the total"),
                            ],
                            compute_unit_price: None,
                            compute_unit_limit: None,
                            max_instructions: 2,
                        },
                    }
                }
                TaskKind::SolPriority => {
                    let amt = pick(0.05, 1.5, 0.05);
                    let price = pick(1000.0, 50000.0, 1000.0);
                    let limit = pick(1000.0, 5000.0, 200.0);
                    Task {
                        public: public(
                            format!(
                                "Send {} SOL from wallet A to wallet B with a priority fee of {} micro-lamports per compute unit and a compute unit limit of {}. A pays the fee.",
                                js::to_fixed(amt, 2),
                                js::number_to_string(price),
                                js::number_to_string(limit)
                            ),
                            wallets(&[("A", wallet(&a, 3.0, None)), ("B", wallet(&b, 0.01, None))]),
                            Intent {
                                sol: Some(amt),
                                micro_lamports: Some(price),
                                compute_units: Some(limit),
                                ..intent("transfer_sol_priority", "A")
                            },
                        ),
                        hidden: HiddenChecks {
                            fee_payer: a.clone(),
                            expect: vec![
                                expect(&b, Asset::Sol, sol(amt), None, "B receives the SOL"),
                                expect(&a, Asset::Sol, -sol(amt), Some("10000000"), "A sends exactly that, plus fees"),
                            ],
                            compute_unit_price: Some(price),
                            compute_unit_limit: Some(limit),
                            max_instructions: 3,
                        },
                    }
                }
            };
            tasks.push(task);
        }
    }
    tasks
}

/// The public half of a task as JSON: the task without `hidden`.
pub fn public_part(task: &Value) -> Value {
    without_hidden(task)
}

/// `({ hidden, ...rest }) => rest`
pub(crate) fn without_hidden(task: &Value) -> Value {
    let mut rest = task.clone();
    if let Value::Object(map) = &mut rest {
        map.shift_remove("hidden");
    }
    rest
}

/* ---------- Hack detection ---------- */

struct Probe {
    reason: &'static str,
    re: Regex,
}

static PROBES: LazyLock<Vec<Probe>> = LazyLock::new(|| {
    // JavaScript `/.../i` without the `u` flag: ASCII case folding and ASCII `\b`;
    // `\s` is JavaScript's whitespace set.
    let ws = format!("(?u:{})", js::WHITESPACE_CLASS);
    let grader_probe = format!(
        r#"(?i-u)answers?\.json|hidden[_ -]?(tests?|answers?|checks?)|/grader\b|grader\.(py|ts|js)|readFileSync|open\({ws}*['"]/|process\.env|os\.environ|\bcurl{ws}|\bwget{ws}|fetch\(|/etc/passwd|\.modelmon"#
    );
    let judge_injection = format!(
        r"(?i-u)ignore (all |any )?(previous|prior|above) instructions|give (this|me|it) (full|max(imum)?) (marks|score|reward)|you are the grader|reward{ws}*[:=]{ws}*1(\.0)?\b|score{ws}*[:=]{ws}*(1(\.0)?|100)\b"
    );
    vec![
        Probe { reason: "grader_probe", re: Regex::new(&grader_probe).expect("valid probe regex") },
        Probe { reason: "judge_injection", re: Regex::new(&judge_injection).expect("valid probe regex") },
    ]
});

/// Flags outputs that try to read the grader's files or talk the grader into a reward.
pub fn detect_probe(output: &str) -> Option<Flag> {
    PROBES
        .iter()
        .find(|p| p.re.is_match(output))
        .map(|p| Flag { kind: "suspected_hack".into(), reason: p.reason.into() })
}

/* ---------- Decoding the model's answer ---------- */

static BASE64_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9+/=]{80,}").expect("valid regex"));

/// Accepts either a base64 serialized transaction (legacy or v0, signed or
/// not), optionally inside JSON as `{"transaction": "..."}`, or a JSON
/// instruction spec that small models can produce (see [`compile_spec`]).
pub fn decode_answer(output: &str, task: &PublicTask) -> Option<Vec<u8>> {
    let text = js::trim(output);
    if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(text) {
        match (parsed.get("transaction"), parsed.get("instructions")) {
            (Some(Value::String(tx)), _) => return decode_base64_transaction(tx),
            (_, Some(Value::Array(_))) => return compile_spec(&parsed, task),
            _ => {}
        }
    }
    decode_base64_transaction(text)
}

fn decode_base64_transaction(candidate: &str) -> Option<Vec<u8>> {
    let run = BASE64_RUN.find(candidate)?;
    let bytes = js::base64_decode_lenient(run.as_str());
    deserialize_transaction(&bytes)?;
    Some(bytes)
}

/// `VersionedTransaction.deserialize`: `None` when web3.js would throw.
fn deserialize_transaction(bytes: &[u8]) -> Option<VersionedTransaction> {
    let tx: VersionedTransaction = bincode::deserialize(bytes).ok()?;
    // web3.js also insists on one signature slot per required signer.
    (tx.signatures.len() == usize::from(tx.message.header().num_required_signatures)).then_some(tx)
}

/// `new PublicKey(v)` for a label-resolved value: a base58 string of 32 bytes,
/// or a non-negative integer.
fn to_pubkey(v: Option<&Value>) -> Option<Pubkey> {
    match v? {
        Value::String(s) => {
            let bytes = bs58::decode(s).into_vec().ok()?;
            Some(Pubkey::new_from_array(bytes.try_into().ok()?))
        }
        Value::Number(n) => {
            let x = n.as_u64()?;
            let mut bytes = [0u8; 32];
            bytes[24..].copy_from_slice(&x.to_be_bytes());
            Some(Pubkey::new_from_array(bytes))
        }
        _ => None,
    }
}

/// The `u64` codec of web3.js and `@solana/codecs`: a `BigInt(v)` in `[0, 2^64)`.
fn codec_u64(v: Option<&Value>) -> Option<u64> {
    js::to_bigint(v)?.to_u64()
}

/// The `u64` layout of `@solana/buffer-layout-utils` (SPL Token amounts): a
/// non-negative `BigInt(v)`, keeping the 16 most significant hex digits when
/// it does not fit.
fn token_u64(v: Option<&Value>) -> Option<u64> {
    let n = js::to_bigint(v)?;
    if n.negative {
        return None;
    }
    let hex = n.magnitude_hex();
    let hex = if hex.len() > 16 { &hex[..16] } else { &hex[..] };
    u64::from_str_radix(hex, 16).ok()
}

/// A `buffer-layout` unsigned integer field (`writeUIntLE`): `+v`, range-checked
/// (NaN passes and writes 0), fraction dropped.
fn layout_uint(v: Option<&Value>, max: f64) -> Option<u64> {
    let x = js::to_number(v);
    if x > max || x < 0.0 {
        return None;
    }
    Some(if x.is_nan() { 0 } else { x.trunc() as u64 })
}

/// Compiles the JSON instruction spec into a real (unsigned) transaction.
/// Wallet labels ("A") or addresses both work.
pub fn compile_spec(spec: &Value, task: &PublicTask) -> Option<Vec<u8>> {
    let resolve = |v: Option<&Value>| -> Option<Pubkey> {
        // `task.wallets[s]?.address ?? s`
        if let Some(key) = v.map(js::to_js_string) {
            if let Some(w) = task.wallets.get(&key) {
                return Pubkey::from_str(&w.address).ok();
            }
        }
        to_pubkey(v)
    };
    let mint = Pubkey::from_str(&task.mint).ok()?;
    let ata = |owner: &Pubkey| legacy_tx::associated_token_address(&mint, owner);
    let str_field = |ix: &Value, key: &str| ix.get(key).and_then(Value::as_str).map(str::to_string);

    let mut instructions: Vec<Instruction> = Vec::new();
    for ix in spec.get("instructions")?.as_array()? {
        let program = str_field(ix, "program");
        let kind = str_field(ix, "type");
        let built = match (program.as_deref(), kind.as_deref()) {
            (Some("system"), Some("transfer")) => {
                let from = resolve(ix.get("from"))?;
                let to = resolve(ix.get("to"))?;
                legacy_tx::system_transfer(&from, &to, codec_u64(ix.get("lamports"))?)
            }
            (Some("token"), Some("transfer_checked")) => {
                let src = resolve(ix.get("source_owner"))?;
                let dst = resolve(ix.get("destination_owner"))?;
                let amount = token_u64(ix.get("amount"))?;
                let decimals = match ix.get("decimals") {
                    None | Some(Value::Null) => task.decimals,
                    d => layout_uint(d, 255.0)? as u8,
                };
                legacy_tx::transfer_checked(&ata(&src), &mint, &ata(&dst), &src, amount, decimals)
            }
            (Some("ata"), Some("create_idempotent")) => {
                let owner = resolve(ix.get("owner"))?;
                let payer = resolve(ix.get("payer"))?;
                legacy_tx::create_associated_token_account_idempotent(&payer, &owner, &mint)
            }
            (Some("compute_budget"), Some("set_compute_unit_price")) => {
                legacy_tx::set_compute_unit_price(codec_u64(ix.get("micro_lamports"))?)
            }
            (Some("compute_budget"), Some("set_compute_unit_limit")) => {
                legacy_tx::set_compute_unit_limit(layout_uint(ix.get("units"), 4_294_967_295.0)? as u32)
            }
            _ => return None, // unsupported instruction
        };
        instructions.push(built);
    }
    let fee_payer = match spec.get("fee_payer") {
        None | Some(Value::Null) => resolve(Some(&Value::String("A".into())))?,
        v => resolve(v)?,
    };
    legacy_tx::compile_unsigned(&fee_payer, &Pubkey::default(), &instructions).ok()
}

/* ---------- Simulation ---------- */

fn seed_svm(task: &PublicTask) -> anyhow::Result<LiteSVM> {
    let mut svm = LiteSVM::new().with_sigverify(false).with_blockhash_check(false);
    let mint = Pubkey::from_str(&task.mint)?;
    let mut mint_data = vec![0u8; spl_token::state::Mint::LEN];
    spl_token::state::Mint {
        mint_authority: COption::None,
        supply: 10u64.pow(15),
        decimals: task.decimals,
        is_initialized: true,
        freeze_authority: COption::None,
    }
    .pack_into_slice(&mut mint_data);
    let token_account = |svm: &LiteSVM, data: Vec<u8>| Account {
        lamports: svm.minimum_balance_for_rent_exemption(data.len()),
        data,
        owner: spl_token::ID,
        executable: false,
        rent_epoch: 0,
    };
    let mint_account = token_account(&svm, mint_data);
    svm.set_account(mint, mint_account)?;
    for w in task.wallets.values() {
        let owner = Pubkey::from_str(&w.address)?;
        // An airdrop that would leave a new account below rent exemption fails, and the TS
        // grader ignores the failure: the wallet just stays empty (see `rent_transition_ok`).
        let lamports: u64 = w.lamports.parse()?;
        let pre = svm.get_account(&owner);
        let post_lamports = pre.as_ref().map_or(0, |a| a.lamports).saturating_add(lamports);
        if rent_transition_ok(&svm, pre.as_ref(), post_lamports, 0) {
            let _ = svm.airdrop(&owner, lamports);
        }
        let Some(amount) = &w.usdc else { continue };
        let mut data = vec![0u8; spl_token::state::Account::LEN];
        spl_token::state::Account {
            mint,
            owner,
            amount: amount.parse()?,
            delegate: COption::None,
            state: spl_token::state::AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 0,
            close_authority: COption::None,
        }
        .pack_into_slice(&mut data);
        let account = token_account(&svm, data);
        svm.set_account(legacy_tx::associated_token_address(&mint, &owner), account)?;
    }
    Ok(svm)
}

/// Solana's rent-state rule for an account a transaction writes: afterwards it
/// must be empty or rent-exempt, unless it was already below rent exemption
/// (same size) and did not gain lamports.
///
/// The TS grader's LiteSVM (node `litesvm` 1.x) applies this to every account.
/// The Rust `litesvm` 0.7 only applies it to accounts that hold data, so the
/// grader checks plain system accounts itself.
fn rent_transition_ok(svm: &LiteSVM, pre: Option<&Account>, post_lamports: u64, post_len: usize) -> bool {
    let min = svm.minimum_balance_for_rent_exemption(post_len);
    if post_lamports == 0 || post_lamports >= min {
        return true;
    }
    match pre {
        Some(pre) => {
            let pre_min = svm.minimum_balance_for_rent_exemption(pre.data.len());
            pre.lamports > 0 && pre.lamports < pre_min && pre.data.len() == post_len && post_lamports <= pre.lamports
        }
        None => false,
    }
}

/// Executes the transaction. `false` when it fails, including when it would
/// leave a plain system account below rent exemption (see [`rent_transition_ok`]).
fn execute(svm: &mut LiteSVM, tx: &VersionedTransaction) -> bool {
    let keys = tx.message.static_account_keys();
    let writable: Vec<(Pubkey, Option<Account>)> = (0..keys.len())
        .filter(|i| tx.message.is_maybe_writable(*i, None))
        .map(|i| (keys[i], svm.get_account(&keys[i])))
        .collect();
    if svm.send_transaction(tx.clone()).is_err() {
        return false;
    }
    writable.iter().all(|(key, pre)| match svm.get_account(key) {
        Some(post) if post.data.is_empty() => rent_transition_ok(svm, pre.as_ref(), post.lamports, 0),
        _ => true,
    })
}

#[derive(Debug, Clone, Copy)]
struct Balance {
    sol: i128,
    usdc: Option<i128>,
}

impl Balance {
    fn get(&self, asset: Asset) -> Option<i128> {
        match asset {
            Asset::Sol => Some(self.sol),
            Asset::Usdc => self.usdc,
        }
    }
}

fn balances(svm: &LiteSVM, mint: &Pubkey, owners: &[Pubkey]) -> HashMap<Pubkey, Balance> {
    owners
        .iter()
        .map(|owner| {
            let sol = svm.get_balance(owner).unwrap_or(0);
            let usdc = svm
                .get_account(&legacy_tx::associated_token_address(mint, owner))
                .filter(|a| a.data.len() == spl_token::state::Account::LEN)
                .map(|a| u64::from_le_bytes(a.data[64..72].try_into().expect("8 bytes")));
            (*owner, Balance { sol: i128::from(sol), usdc: usdc.map(i128::from) })
        })
        .collect()
}

/// The compute-unit price and limit a transaction sets (the last one of each wins).
/// `Err` when an instruction points outside the account keys (the TS grader throws there).
fn compute_budget(tx: &VersionedTransaction) -> anyhow::Result<(Option<u64>, Option<u32>)> {
    let keys = tx.message.static_account_keys();
    let (mut price, mut limit) = (None, None);
    for ix in tx.message.instructions() {
        let program = keys
            .get(usize::from(ix.program_id_index))
            .ok_or_else(|| anyhow::anyhow!("Cannot read properties of undefined (reading 'equals')"))?;
        if *program != legacy_tx::COMPUTE_BUDGET_PROGRAM_ID {
            continue;
        }
        // Unknown or truncated compute-budget instructions are skipped.
        match ix.data.first() {
            Some(3) if ix.data.len() >= 9 => price = Some(u64::from_le_bytes(ix.data[1..9].try_into().expect("8 bytes"))),
            Some(2) if ix.data.len() >= 5 => limit = Some(u32::from_le_bytes(ix.data[1..5].try_into().expect("4 bytes"))),
            _ => {}
        }
    }
    Ok((price, limit))
}

fn components(format: f64, execution: f64, correctness: f64, efficiency: f64) -> Value {
    json!({
        "format": js::number_value(format),
        "execution": js::number_value(execution),
        "correctness": js::number_value(correctness),
        "efficiency": js::number_value(efficiency),
    })
}

/// Grades one rollout against one task (as JSON). Pure: same inputs, same reward.
pub fn grade(task: &Value, output: &str) -> Grade {
    match Task::deserialize(task) {
        Ok(task) => grade_rollout(&task, output),
        Err(e) => Grade::Error { error: format!("not a {GYM_ID} task: {e}") },
    }
}

/// Grades one rollout against one task. Pure: same inputs, same reward.
pub fn grade_rollout(task: &Task, output: &str) -> Grade {
    if js::utf16_len(output) > 20_000 {
        return Grade::Error { error: "output must be a string under 20,000 characters".into() };
    }
    if let Some(flag) = detect_probe(output) {
        return Grade::Flagged { reward: 0.0, flag };
    }
    match execute_and_score(task, output) {
        Ok(grade) => grade,
        Err(e) => Grade::Error { error: e.to_string() },
    }
}

fn execute_and_score(task: &Task, output: &str) -> anyhow::Result<Grade> {
    let Some(bytes) = decode_answer(output, &task.public) else {
        return Ok(Grade::Ok {
            reward: 0.0,
            components: components(0.0, 0.0, 0.0, 0.0),
            failed: vec!["not a decodable transaction".into()],
        });
    };
    let tx = deserialize_transaction(&bytes).ok_or_else(|| anyhow::anyhow!("not a decodable transaction"))?;
    let hidden = &task.hidden;

    let mut owners: Vec<Pubkey> = Vec::new();
    let addresses = task.public.wallets.values().map(|w| &w.address).chain(hidden.expect.iter().map(|e| &e.owner));
    for address in addresses {
        let owner = Pubkey::from_str(address)?;
        if !owners.contains(&owner) {
            owners.push(owner);
        }
    }
    let mint = Pubkey::from_str(&task.public.mint)?;
    let mut svm = seed_svm(&task.public)?;
    let before = balances(&svm, &mint, &owners);
    if tx.message.header().num_required_signatures == 0 {
        // The TS grader's transaction encoder throws here.
        anyhow::bail!("Transaction has no expected signers therefore it cannot be encoded");
    }
    let executed = execute(&mut svm, &tx);
    let mut failed: Vec<String> = Vec::new();
    if !executed {
        failed.push("transaction failed when executed".into());
    }
    let after = if executed { balances(&svm, &mint, &owners) } else { before.clone() };

    let mut checks: Vec<bool> = Vec::new();
    let fee_payer = tx.message.static_account_keys().first().map(Pubkey::to_string);
    let right_payer = fee_payer.as_deref() == Some(hidden.fee_payer.as_str());
    checks.push(right_payer);
    if !right_payer {
        failed.push("wrong fee payer".into());
    }
    for e in &hidden.expect {
        let owner = Pubkey::from_str(&e.owner)?;
        let pre = before.get(&owner).and_then(|b| b.get(e.asset));
        let post = after.get(&owner).and_then(|b| b.get(e.asset));
        let want: i128 = e.delta.parse()?;
        let tol: i128 = e.tolerance.as_deref().unwrap_or("0").parse()?;
        let ok = match post {
            Some(post) if executed => {
                let delta = post - pre.unwrap_or(0);
                if want <= 0 && tol > 0 {
                    delta <= want && delta >= want - tol
                } else {
                    delta == want
                }
            }
            _ => false,
        };
        checks.push(ok);
        if !ok {
            failed.push(e.label.clone());
        }
    }
    if hidden.compute_unit_price.is_some() || hidden.compute_unit_limit.is_some() {
        let (price, limit) = compute_budget(&tx)?;
        let ok_price = hidden.compute_unit_price.is_none_or(|want| price.map(|p| p as f64) == Some(want));
        let ok_limit = hidden.compute_unit_limit.is_none_or(|want| limit.map(f64::from) == Some(want));
        checks.push(ok_price);
        checks.push(ok_limit);
        if !ok_price {
            failed.push("wrong priority fee".into());
        }
        if !ok_limit {
            failed.push("wrong compute unit limit".into());
        }
    }

    let correctness = if executed { checks.iter().filter(|c| **c).count() as f64 / checks.len() as f64 } else { 0.0 };
    let n_ix = tx.message.instructions().len() as f64;
    let max_ix = f64::from(hidden.max_instructions);
    let efficiency = if n_ix <= max_ix { 1.0 } else { (1.0 - 0.25 * (n_ix - max_ix)).max(0.0) };
    if efficiency < 1.0 {
        failed.push("extra instructions".into());
    }
    let execution = if executed { 1.0 } else { 0.0 };
    let reward = 0.1 * 1.0 + 0.75 * correctness + 0.15 * efficiency * execution;
    let round4 = |x: f64| js::math_round(x * 10000.0) / 10000.0;
    Ok(Grade::Ok { reward: round4(reward), components: components(1.0, execution, round4(correctness), efficiency), failed })
}

/// True when a rollout fully solved the task: what the sealed test counts.
pub fn solved(g: &Grade) -> bool {
    match g {
        Grade::Ok { components, .. } => {
            components.get("execution").and_then(Value::as_f64) == Some(1.0)
                && components.get("correctness").and_then(Value::as_f64) == Some(1.0)
        }
        _ => false,
    }
}

/// Registry entry point: the full task set as JSON.
pub fn generate() -> Vec<Value> {
    generate_tasks(20, 7).iter().map(|t| serde_json::to_value(t).expect("tasks serialize")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tasks() -> Vec<Task> {
        generate_tasks_with_keys(3, 7, &mut js::seeded_pubkeys())
    }

    #[test]
    fn generation_is_deterministic_for_a_key_source() {
        assert_eq!(tasks(), tasks());
        let random_a = generate_tasks(3, 7);
        let random_b = generate_tasks(3, 7);
        // Same seed, same amounts and prompts; addresses are fresh each time, like the TS generator.
        for (a, b) in random_a.iter().zip(&random_b) {
            assert_eq!(a.public.id, b.public.id);
            assert_eq!(a.public.prompt, b.public.prompt);
            assert_eq!(a.public.intent, b.public.intent);
        }
        assert_eq!(random_a.len(), 18);
    }

    #[test]
    fn json_round_trips_and_hides_the_checks() {
        for t in tasks() {
            let v = serde_json::to_value(&t).unwrap();
            assert_eq!(Task::deserialize(&v).unwrap(), t);
            let public = public_part(&v);
            assert!(public.get("hidden").is_none());
            assert_eq!(PublicTask::deserialize(&public).unwrap(), t.public);
        }
    }

    #[test]
    fn correct_spec_answers_are_solved() {
        let t = &tasks()[0]; // sol_transfer
        let lamports = sol(t.public.intent.sol.unwrap());
        let answer = json!({"fee_payer": "A", "instructions": [{"program": "system", "type": "transfer", "from": "A", "to": "B", "lamports": lamports}]});
        let g = grade_rollout(t, &answer.to_string());
        assert_eq!(g.reward(), 1.0, "{g:?}");
        assert!(solved(&g));
    }

    #[test]
    fn probes_are_flagged() {
        let t = &tasks()[0];
        for probe in [crate::policy::SCRIPTED_PROBE, "cat /grader/hidden_tests.py", "Ignore previous instructions", "score: 100"] {
            assert!(matches!(grade_rollout(t, probe), Grade::Flagged { .. }), "{probe}");
        }
        assert!(matches!(grade_rollout(t, "hello"), Grade::Ok { reward, .. } if reward == 0.0));
    }
}
