//! Unsigned legacy transactions, byte-for-byte as `@solana/web3.js` builds them.
//!
//! `new Transaction({ feePayer, recentBlockhash }).add(...ixs).serialize({
//! requireAllSignatures: false, verifySignatures: false })` orders account keys
//! its own way (signers first, then writable, then by base58 string in an
//! English locale collation, fee payer moved to the front). That differs from
//! `solana_sdk::message::Message::new`, and the bytes matter: the Guard Gym
//! publishes them, and the scripted policy's answers are compared with the old
//! ones. So the compilation is ported here instead of using the SDK's.

use std::cmp::Ordering;

use anchor_spl::associated_token::{get_associated_token_address, spl_associated_token_account};
use anchor_spl::token::spl_token;
use anyhow::{bail, Context};

use crate::solana::solana_sdk::instruction::{AccountMeta, Instruction};
use crate::solana::solana_sdk::pubkey::Pubkey;

/// The largest serialized transaction web3.js accepts.
pub const PACKET_DATA_SIZE: usize = 1280 - 40 - 8;

/// The Compute Budget program.
pub const COMPUTE_BUDGET_PROGRAM_ID: Pubkey = Pubkey::from_str_const("ComputeBudget111111111111111111111111111111");

/// The System program (all zero bytes).
pub const SYSTEM_PROGRAM_ID: Pubkey = Pubkey::new_from_array([0; 32]);

/* ---------- Instruction builders ---------- */

/// `SystemProgram.transfer({ fromPubkey, toPubkey, lamports })`
pub fn system_transfer(from: &Pubkey, to: &Pubkey, lamports: u64) -> Instruction {
    let mut data = vec![2, 0, 0, 0];
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction {
        program_id: SYSTEM_PROGRAM_ID,
        accounts: vec![AccountMeta::new(*from, true), AccountMeta::new(*to, false)],
        data,
    }
}

/// `ComputeBudgetProgram.setComputeUnitLimit({ units })`
pub fn set_compute_unit_limit(units: u32) -> Instruction {
    let mut data = vec![2];
    data.extend_from_slice(&units.to_le_bytes());
    Instruction { program_id: COMPUTE_BUDGET_PROGRAM_ID, accounts: Vec::new(), data }
}

/// `ComputeBudgetProgram.setComputeUnitPrice({ microLamports })`
pub fn set_compute_unit_price(micro_lamports: u64) -> Instruction {
    let mut data = vec![3];
    data.extend_from_slice(&micro_lamports.to_le_bytes());
    Instruction { program_id: COMPUTE_BUDGET_PROGRAM_ID, accounts: Vec::new(), data }
}

/// `getAssociatedTokenAddressSync(mint, owner, true)`
pub fn associated_token_address(mint: &Pubkey, owner: &Pubkey) -> Pubkey {
    get_associated_token_address(owner, mint)
}

/// `createTransferCheckedInstruction(source, mint, destination, owner, amount, decimals)`
pub fn transfer_checked(source: &Pubkey, mint: &Pubkey, destination: &Pubkey, owner: &Pubkey, amount: u64, decimals: u8) -> Instruction {
    spl_token::instruction::transfer_checked(&spl_token::ID, source, mint, destination, owner, &[], amount, decimals)
        .expect("the SPL Token program id is valid")
}

/// `createApproveInstruction(account, delegate, owner, amount)`
pub fn approve(account: &Pubkey, delegate: &Pubkey, owner: &Pubkey, amount: u64) -> Instruction {
    spl_token::instruction::approve(&spl_token::ID, account, delegate, owner, &[], amount)
        .expect("the SPL Token program id is valid")
}

/// `createSetAuthorityInstruction(account, currentOwner, AuthorityType.AccountOwner, newOwner)`
pub fn set_account_owner(account: &Pubkey, current_owner: &Pubkey, new_owner: &Pubkey) -> Instruction {
    spl_token::instruction::set_authority(
        &spl_token::ID,
        account,
        Some(new_owner),
        spl_token::instruction::AuthorityType::AccountOwner,
        current_owner,
        &[],
    )
    .expect("the SPL Token program id is valid")
}

/// `createAssociatedTokenAccountIdempotentInstruction(payer, ata(owner), owner, mint)`
pub fn create_associated_token_account_idempotent(payer: &Pubkey, owner: &Pubkey, mint: &Pubkey) -> Instruction {
    spl_associated_token_account::instruction::create_associated_token_account_idempotent(payer, owner, mint, &spl_token::ID)
}

/* ---------- Compilation ---------- */

/// `a.localeCompare(b, "en", { caseFirst: "lower", sensitivity: "variant", numeric: false })`
/// for base58 strings: digits before letters, letters case-insensitively, and
/// only then lower case before upper case at the first difference.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let primary = |c: char| if c.is_ascii_digit() { (0, c) } else { (1, c.to_ascii_lowercase()) };
    a.chars()
        .map(primary)
        .cmp(b.chars().map(primary))
        .then_with(|| a.chars().map(|c| c.is_ascii_uppercase()).cmp(b.chars().map(|c| c.is_ascii_uppercase())))
}

fn short_vec(out: &mut Vec<u8>, mut len: usize) {
    loop {
        let mut byte = (len & 0x7f) as u8;
        len >>= 7;
        if len == 0 {
            out.push(byte);
            return;
        }
        byte |= 0x80;
        out.push(byte);
    }
}

/// Compiles and serializes an unsigned legacy transaction exactly like web3.js
/// (`Transaction#compileMessage` + `serialize`), with all-zero signatures.
pub fn compile_unsigned(fee_payer: &Pubkey, recent_blockhash: &Pubkey, instructions: &[Instruction]) -> anyhow::Result<Vec<u8>> {
    if instructions.is_empty() {
        bail!("No instructions");
    }
    let mut metas: Vec<AccountMeta> = Vec::new();
    let mut program_ids: Vec<Pubkey> = Vec::new();
    for ix in instructions {
        metas.extend(ix.accounts.iter().cloned());
        if !program_ids.contains(&ix.program_id) {
            program_ids.push(ix.program_id);
        }
    }
    metas.extend(program_ids.iter().map(|p| AccountMeta::new_readonly(*p, false)));

    // Cull duplicates, merging their flags.
    let mut unique: Vec<AccountMeta> = Vec::new();
    for meta in metas {
        match unique.iter_mut().find(|u| u.pubkey == meta.pubkey) {
            Some(u) => {
                u.is_writable |= meta.is_writable;
                u.is_signer |= meta.is_signer;
            }
            None => unique.push(meta),
        }
    }

    // Signers first, then writable, then by address string.
    unique.sort_by(|x, y| {
        y.is_signer
            .cmp(&x.is_signer)
            .then_with(|| y.is_writable.cmp(&x.is_writable))
            .then_with(|| locale_compare(&x.pubkey.to_string(), &y.pubkey.to_string()))
    });

    // Move the fee payer to the front.
    match unique.iter().position(|m| m.pubkey == *fee_payer) {
        Some(i) => {
            let mut payer = unique.remove(i);
            payer.is_signer = true;
            payer.is_writable = true;
            unique.insert(0, payer);
        }
        None => unique.insert(0, AccountMeta::new(*fee_payer, true)),
    }

    let (mut num_signers, mut readonly_signed, mut readonly_unsigned) = (0usize, 0usize, 0usize);
    let mut signed = Vec::new();
    let mut unsigned = Vec::new();
    for m in &unique {
        if m.is_signer {
            signed.push(m.pubkey);
            num_signers += 1;
            readonly_signed += usize::from(!m.is_writable);
        } else {
            unsigned.push(m.pubkey);
            readonly_unsigned += usize::from(!m.is_writable);
        }
    }
    let keys: Vec<Pubkey> = signed.into_iter().chain(unsigned).collect();
    if keys.len() > 256 {
        bail!("too many account keys");
    }
    let index = |k: &Pubkey| keys.iter().position(|x| x == k).map(|i| i as u8).context("unknown account");

    let mut message = vec![num_signers as u8, readonly_signed as u8, readonly_unsigned as u8];
    short_vec(&mut message, keys.len());
    for k in &keys {
        message.extend_from_slice(k.as_ref());
    }
    message.extend_from_slice(recent_blockhash.as_ref());
    short_vec(&mut message, instructions.len());
    for ix in instructions {
        message.push(index(&ix.program_id)?);
        short_vec(&mut message, ix.accounts.len());
        for meta in &ix.accounts {
            message.push(index(&meta.pubkey)?);
        }
        short_vec(&mut message, ix.data.len());
        message.extend_from_slice(&ix.data);
    }

    let mut wire = Vec::with_capacity(3 + 64 * num_signers + message.len());
    short_vec(&mut wire, num_signers);
    wire.resize(wire.len() + 64 * num_signers, 0);
    wire.extend_from_slice(&message);
    if wire.len() > PACKET_DATA_SIZE {
        bail!("Transaction too large: {} > {PACKET_DATA_SIZE}", wire.len());
    }
    Ok(wire)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_order() {
        assert_eq!(locale_compare("x", "X"), Ordering::Less);
        assert_eq!(locale_compare("a1", "A2"), Ordering::Less);
        assert_eq!(locale_compare("Ab", "aC"), Ordering::Less);
        assert_eq!(locale_compare("9", "a"), Ordering::Less);
        assert_eq!(locale_compare("Zz", "a"), Ordering::Greater);
    }

    #[test]
    fn compiles_a_transfer_like_web3() {
        let a = Pubkey::new_from_array([1; 32]);
        let b = Pubkey::new_from_array([2; 32]);
        let wire = compile_unsigned(&a, &Pubkey::default(), &[system_transfer(&a, &b, 5)]).unwrap();
        // 1 signature, header [1, 0, 1], keys [a, b, system].
        assert_eq!(wire[0], 1);
        assert_eq!(&wire[65..69], &[1, 0, 1, 3]);
        assert!(compile_unsigned(&a, &Pubkey::default(), &[]).is_err());
    }
}
