/**
 * JSON shapes the Modélmon API (the Rust server in ../backend) returns, as the
 * frontend reads them. Copied from the former Next.js route handlers so the
 * components keep the same types.
 */

import type { RealmGym } from "./realms";
import type { Gym } from "./types";

/* ---------- Trust layer: program config, grader records, Gyms ---------- */

export type HardwareName = "none" | "tdx" | "sev-snp";

export type ConfigView = {
  address: string;
  attestationAuthority: string;
  allowUnattested: boolean;
  timelockSecs: number;
  approved: string[];
  mint: string;
  treasury: string;
};

export type GraderView = {
  key: string;
  record: string;
  exists: boolean;
  hardware?: HardwareName;
  /** Who wrote the record: an attestation authority today; "scc" once SCC's program is public. */
  source?: "attestation-authority" | "scc";
  codeHash?: string;
  reportSlot?: number;
  expiresAt?: number;
  /** Not expired, at the time of the read. */
  live: boolean;
  /** The record's code hash is on the program's approved list. */
  approved: boolean;
  /** The program accepts hardware = none only while the devnet config allows it. */
  acceptedBecauseDevnet: boolean;
  offchainCheck?: { by: string; checksum: string; url: string };
};

export type GymChainView = {
  gymId: string;
  address: string;
  grader: string;
  graderVersion: string;
  pricePerRep: number;
  split: { leaderBps: number; contributorBps: number; platformBps: number };
  trainTasks: number;
  heldoutTasks: number;
  exclusiveUntil: number | null;
  leader: string;
};

/* ---------- Channels and rollouts ---------- */

export type SandboxStatus = "grading" | "scored" | "flagged" | "error";
export type Sandbox = {
  /** Position in the channel's tab, counted from the first graded rollout. Stable, used in URLs. */
  rep: number;
  group: number;
  /** The trainer's rollout id within its group, when known. */
  id?: string;
  status: SandboxStatus;
  /** This rollout's own reward, from the grader's response. */
  reward?: number;
  /** Mean of its group, when the per-rollout reward is no longer in the grader's recent feed. */
  groupMean?: number;
  at: number;
};

/** `GET /api/v1/channels/{channel}`: one payment channel and what the sealed grader did with its rollouts. */
export type ChannelView = {
  channel: string;
  gymId: string;
  trainer: string;
  deposit: number;
  cumulative: number;
  reps: number;
  groups: number;
  flagged: number;
  /** The trainer's latest signed running total: a public signed message, not a secret. */
  latestVoucher: { cumulative: number; signature: string } | null;
  open: boolean;
  openTx: string | null;
  expiresAt: number | null;
  refused: { signature: string; at: number | null }[];
  settled: {
    tx: string;
    amount: number;
    leader: number;
    contributors: number;
    platform: number;
    refund: number;
  } | null;
  meanHistory: { group: number; mean: number }[];
  inFlight: number;
  recent: Sandbox[];
  focus: {
    sandbox: Sandbox;
    group: {
      index: number;
      trainerGroupId: string | undefined;
      size: number;
      mean: number;
      at: number;
      firstRep: number;
      lastRep: number;
      latencyMs: number | undefined;
      rewards: { status: string; reward: number | null }[] | undefined;
    };
    taskId: string | undefined;
    flagReason: string | undefined;
    voucher: { before: number; after: number; charged: number };
  } | null;
};

/* ---------- Run attestations and Gym results ---------- */

export type WalletRole = "channel-trainer" | "linked" | "unlinked";
export type RunAttestation = {
  runId: string;
  gymId: string;
  channel: string;
  recordRunId: string;
  result: string;
  tx: string;
  wallet: string;
  walletRole: WalletRole;
  trainer: string;
  message: string;
  signature: string;
  walletHash: string;
  before: number;
  after: number;
  reps: number;
  recordedAt: string;
};

export type GymResult = {
  address: string;
  kind: "training-reward" | "held-out" | "badge";
  before: number;
  after: number;
  ci: number;
  heldoutN: number;
  reps: number;
  recordedAt: number;
  grader: { key: string; record: string; hardware?: string };
  wallet?: { address: string; role: WalletRole; trainer: string; signature: string; hashMatches: boolean; tx: string };
  runId?: string;
};

/* ---------- Gym pages ---------- */

/** A registered Gym, overlaid with its devnet accounts when it is sealed and listed onchain. */
export type GymWithOnchain = Gym & { onchain?: { address: string; grader: string; hardware: string } };

/** `GET /api/gyms/{id}/view`. */
export type GymViewResponse = { kind: "atlas"; gym: RealmGym } | { kind: "registered"; gym: GymWithOnchain };

/** `GET /api/gyms`. */
export type GymsResponse = { gyms: RealmGym[] };
