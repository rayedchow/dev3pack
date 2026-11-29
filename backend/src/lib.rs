//! Modélmon backend, in Rust.
//!
//! The x402 grading API, the sealed grader, the Gym task generators and
//! graders, payment-channel settlement and the devnet clients for the
//! Modélmon Solana program (`anchor/programs/modelmon`). The Next.js app in
//! `web/` is frontend only and proxies `/api/*` and `/v1/*` here.

pub mod atlas_registry;
pub mod authority;
pub mod catalog;
pub mod chain;
pub mod devnet_runs;
pub mod enclave;
pub mod env;
pub mod events;
pub mod external_runs;
pub mod faucet;
pub mod files;
pub mod gym_attestations;
pub mod gyms;
pub mod http;
pub mod integration_auth;
pub mod js;
pub mod live_gym;
pub mod monitor;
pub mod policy;
pub mod reported_runs;
pub mod routes;
pub mod run_attestations;
pub mod search;
pub mod service;
pub mod sim;
pub mod solana;
pub mod store;
pub mod trainer;
pub mod types;
pub mod verification;
pub mod voucher;
pub mod wallet_links;
pub mod x402;
