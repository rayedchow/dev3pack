# Modélmon

Sealed AI training Gyms on Solana: graders that models can't game, pay per rep in USDC over x402, and improvements proven onchain.

RL is now the main way AI models improve, and it depends on graders. Today graders run next to the model being trained, so models learn to game them, and nobody can verify that a model actually got better. In Modélmon, each Gym's answers, hidden tests and grader stay inside a sealed grader. A training agent keeps its own model and GPUs, pays for every graded attempt with USDC over x402, and gets back scores, never answers. A Solana program accepts a payout, a score or a new Gym only if it is signed by a grader with a live onchain record for approved code.

**Results** (held-out tasks, model weights verified on every answer, recorded onchain):

| Model | Gym | Before → after |
|---|---|---|
| Qwen2.5-1.5B (GRPO) | Transaction Guard: spot unsafe transactions an agent is about to sign | **4% → 60%** |
| Cloudflare Clef Flash (decision head only) | Reward-Hack Judge: catch coding agents gaming their evals | **58% → 85%** |

## Deployed on Solana devnet

| What | Address |
|---|---|
| **Modélmon program** (Rust, Anchor) | [`A5svMNEtWG8ac42GccBp1FXR4GkwoqfGqh2QWGYw3nhj`](https://explorer.solana.com/address/A5svMNEtWG8ac42GccBp1FXR4GkwoqfGqh2QWGYw3nhj?cluster=devnet) |
| Test USDC mint | [`EhLQYy2CWXx2VeRt91edqdcVQwSBz4MY9cisxECcG6Nq`](https://explorer.solana.com/address/EhLQYy2CWXx2VeRt91edqdcVQwSBz4MY9cisxECcG6Nq?cluster=devnet) |
| Gym: Transaction Guard | [`4vra1XUqEQ9aMjAwoxVrWm9fbYn48CKWcuJQsZW5WCKP`](https://explorer.solana.com/address/4vra1XUqEQ9aMjAwoxVrWm9fbYn48CKWcuJQsZW5WCKP?cluster=devnet) |
| Gym: Solana Transactions | [`EfHf3tiCtbiBo1ozJZjwz3nHEBapic8C4ngbTjS57869`](https://explorer.solana.com/address/EfHf3tiCtbiBo1ozJZjwz3nHEBapic8C4ngbTjS57869?cluster=devnet) |
| Gym: Reward-Hack Judge | [`A3XTC7qFK9YkXFkVFbTTdyEkJgTexz4nU9Zsb7mh9qRF`](https://explorer.solana.com/address/A3XTC7qFK9YkXFkVFbTTdyEkJgTexz4nU9Zsb7mh9qRF?cluster=devnet) |
| Gym: Reward-Hack Judge v2 | [`wpK966DsWPHed1R423aLUPbfYm7FXHvT2ZRRMaKiEcA`](https://explorer.solana.com/address/wpK966DsWPHed1R423aLUPbfYm7FXHvT2ZRRMaKiEcA?cluster=devnet) |

## Architecture

```
Trainer agent (own GPUs)        Sealed grader (Rust, Intel TDX)          Solana program (Rust, devnet)
  generate rollouts  ──x402──►   verify voucher (off-chain, μs)
  sign voucher per group         grade deterministically (LiteSVM)       ◄─ grader record (approved code)
                    ◄─ rewards   (never answers)                         payment channel (deposit = cap)
                                 settle / record result ───────────────► split payout · improvement record
```

All backend code is Rust:

| Part | Where |
|---|---|
| Solana program (Anchor) | `anchor/programs/modelmon/src/lib.rs` |
| Backend API server (axum): x402 grading API, sealed grader, payment channels, Gym registry, run monitor | `backend/src/` |
| Gym task generators and graders (Solana transactions executed in LiteSVM) | `backend/src/gyms/` |
| Sealed grader: keys, sealing, Phala dstack / Intel TDX attestation | `backend/src/enclave/`, `backend/src/authority.rs` |
| Devnet CLI: setup, trainer, channels, evals | `backend/src/bin/` |
| Frontend (Next.js, proxies `/api` to the Rust server) | `web/` |
| Training jobs (Modal, Python) | `train/` |

The backend depends on the program crate directly, so its account types, instruction builders and error codes come from the same Rust source as the deployed program.

## How it uses Solana

- **Payment channels for x402:** the trainer opens a channel with one SPL Token (USDC) deposit, then signs a running total for each batch. Settlement verifies that signature with Solana's Ed25519 program (instruction-sysvar introspection) and pays the Gym's creator, its contributors and the platform in one transaction, refunding the rest.
- **Grader records:** a grader's key, encryption key, code hash, hardware type and expiry live onchain. Every payout, score and Gym listing is accepted only if signed by a verified grader running approved code. Changes to approved code are public and timelocked.
- **Gym registry and improvement records:** each Gym's price, royalty split and grader version, plus signed before/after results that anyone can verify.

## Safety limits for the training agent

- **Hard budget cap:** the channel deposit is the most the agent can ever spend. Vouchers above it are rejected by the grader and by the program.
- **Pay only for what's graded:** each voucher must cover exactly the work done so far, and settlement can't exceed the trainer's own signed total.
- **Refunds:** if no grader settles, the trainer reclaims the full deposit after a timeout.
- **Verified graders only:** an unverified or tampered grader can't take payment or write scores (`GraderNotVerified`, `CodeNotApproved`).
- **Retries are safe:** idempotency keys prevent double charges, and answers that try to reach the grader are flagged and earn nothing.

## Setup

Prerequisites: Rust (the toolchain is pinned in `backend/rust-toolchain.toml`), Node 22+ and pnpm, a devnet wallet at `~/.config/solana/id.json` with a little devnet SOL, and a repo-root `.env`:

```bash
HELIUS_RPC_URL=https://devnet.helius-rpc.com/?api-key=YOUR_KEY   # any devnet RPC URL; mainnet is refused
```

Run the backend and the app:

```bash
cd backend
cargo run --bin modelmon-server             # API on http://localhost:8787

cd web && pnpm install
pnpm dev                                    # app on http://localhost:3210 (MODELMON_API_URL defaults to :8787)
```

Use the devnet program (with the server running):

```bash
cd backend
cargo run --bin setup-devnet                # mint, config, approve grader code, register grader, list Gyms
cargo run --bin trainer -- --groups 5 --budget 2   # x402 402 → open channel → paid grading → settle → sealed test
```

Live runs appear at `/live`. Tests: `cd backend && cargo test`.

Build and deploy the program yourself (optional):

```bash
cd anchor && anchor build && anchor deploy --provider.cluster devnet
```

## Built with

Rust · Solana · Anchor · SPL Token · anchor-client · LiteSVM · axum · x402 · Phala (Intel TDX) · Helius · Next.js · Modal · Hugging Face TRL · Qwen · Cloudflare Clef
