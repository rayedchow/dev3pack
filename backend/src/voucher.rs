//! Payment-channel vouchers: the trainer's signed running total.
//!
//! Message = `"modelmon:voucher:v1" || channel (32 bytes) || cumulative (u64 LE)`,
//! signed with the trainer's ed25519 wallet key. The onchain `settle`
//! instruction checks exactly this message through the Ed25519 precompile, so
//! a voucher the grader accepts is a voucher Solana will honour.

use anchor_client::solana_sdk::pubkey::Pubkey;
use anchor_client::solana_sdk::signature::Keypair;
use anchor_client::solana_sdk::signer::Signer;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};

pub const VOUCHER_DOMAIN: &[u8] = b"modelmon:voucher:v1";

pub fn voucher_message(channel: &Pubkey, cumulative: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(VOUCHER_DOMAIN.len() + 32 + 8);
    out.extend_from_slice(VOUCHER_DOMAIN);
    out.extend_from_slice(channel.as_ref());
    out.extend_from_slice(&cumulative.to_le_bytes());
    out
}

/// Signs a voucher with the trainer's wallet. Returns the signature in base58.
pub fn sign_voucher(wallet: &Keypair, channel: &Pubkey, cumulative: u64) -> String {
    wallet.sign_message(&voucher_message(channel, cumulative)).to_string()
}

/// Checks a base58 voucher signature against the channel's trainer. Any malformed input is `false`.
pub fn verify_voucher(trainer: &Pubkey, channel: &Pubkey, cumulative: u64, signature: &str) -> bool {
    let Ok(sig) = bs58::decode(signature).into_vec() else { return false };
    let Ok(sig) = <[u8; 64]>::try_from(sig.as_slice()) else { return false };
    let Ok(key) = VerifyingKey::from_bytes(&trainer.to_bytes()) else { return false };
    key.verify(&voucher_message(channel, cumulative), &Signature::from_bytes(&sig)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_layout() {
        let channel = Pubkey::new_from_array([7u8; 32]);
        let m = voucher_message(&channel, 0x0102030405060708);
        assert_eq!(m.len(), 19 + 32 + 8);
        assert_eq!(&m[..19], b"modelmon:voucher:v1");
        assert_eq!(&m[19..51], &[7u8; 32]);
        assert_eq!(&m[51..], &[8, 7, 6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn known_bytes() {
        // Same bytes the TS `voucherMessage` produced for channel = 1111…1 (all zeros) and 1 USDC.
        let m = voucher_message(&Pubkey::default(), 1_000_000);
        assert_eq!(hex::encode(&m[51..]), "40420f0000000000");
    }

    /// Signed by tweetnacl with seed [3]*32 over channel [7]*32 and 1 USDC.
    #[test]
    fn matches_tweetnacl() {
        let wallet = Keypair::new_from_array([3u8; 32]);
        assert_eq!(wallet.pubkey().to_string(), "GyGKxMyg1p9SsHfm15MkNUu1u9TN2JtTspcdmrtGUdse");
        let channel = Pubkey::new_from_array([7u8; 32]);
        let sig = "vE5gW2tvgQhNgu9UHt5H8KbtQYvUyCgmepZjX6AsZgvHhZDHUb1QKso4NgoCCmu1YJA6cuZq3P4k1YPHp3AektU";
        assert_eq!(sign_voucher(&wallet, &channel, 1_000_000), sig);
        assert!(verify_voucher(&wallet.pubkey(), &channel, 1_000_000, sig));
    }

    #[test]
    fn sign_then_verify() {
        let wallet = Keypair::new();
        let channel = Pubkey::new_unique();
        let sig = sign_voucher(&wallet, &channel, 42_000);
        assert!(verify_voucher(&wallet.pubkey(), &channel, 42_000, &sig));
        assert!(!verify_voucher(&wallet.pubkey(), &channel, 42_001, &sig));
        assert!(!verify_voucher(&Keypair::new().pubkey(), &channel, 42_000, &sig));
        assert!(!verify_voucher(&wallet.pubkey(), &Pubkey::new_unique(), 42_000, &sig));
        assert!(!verify_voucher(&wallet.pubkey(), &channel, 42_000, "not-base58!"));
        assert!(!verify_voucher(&wallet.pubkey(), &channel, 42_000, "abc"));
    }
}
