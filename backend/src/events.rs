//! The live event feed behind the visualizer (`GET /api/v1/events`).
//!
//! Every event is real: emitted by the code path that did the thing, with
//! transaction signatures where something went onchain. Events never carry
//! secrets: no answer keys, hidden checks or private keys, and model outputs
//! only as a short preview.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Lane {
    Trainer,
    Enclave,
    Solana,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FeedEvent {
    pub id: u64,
    pub at: String,
    pub lane: Lane,
    pub kind: String,
    /// One line a person can read.
    pub text: String,
    /// Devnet transaction signature, when something landed (or failed) onchain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// What callers fill in; `id` and `at` are assigned by the bus.
#[derive(Debug, Clone)]
pub struct NewEvent {
    pub lane: Lane,
    pub kind: String,
    pub text: String,
    pub tx: Option<String>,
    pub ok: Option<bool>,
    pub data: Option<serde_json::Value>,
}

impl NewEvent {
    pub fn new(lane: Lane, kind: impl Into<String>, text: impl Into<String>) -> Self {
        Self { lane, kind: kind.into(), text: text.into(), tx: None, ok: None, data: None }
    }
    pub fn tx(mut self, tx: Option<String>) -> Self {
        self.tx = tx;
        self
    }
    pub fn ok(mut self, ok: bool) -> Self {
        self.ok = Some(ok);
        self
    }
    pub fn data(mut self, data: serde_json::Value) -> Self {
        self.data = Some(data);
        self
    }
}

struct Bus {
    recent: Mutex<(VecDeque<FeedEvent>, u64)>,
    sender: broadcast::Sender<FeedEvent>,
}

fn bus() -> &'static Bus {
    static BUS: OnceLock<Bus> = OnceLock::new();
    BUS.get_or_init(|| Bus { recent: Mutex::new((VecDeque::new(), 1)), sender: broadcast::channel(512).0 })
}

pub fn emit(e: NewEvent) -> FeedEvent {
    let b = bus();
    let event = {
        let mut guard = b.recent.lock().unwrap();
        let (recent, next) = &mut *guard;
        let event = FeedEvent {
            id: *next,
            at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            lane: e.lane,
            kind: e.kind,
            text: e.text,
            tx: e.tx,
            ok: e.ok,
            data: e.data,
        };
        *next += 1;
        recent.push_back(event.clone());
        while recent.len() > 500 {
            recent.pop_front();
        }
        event
    };
    let _ = b.sender.send(event.clone());
    event
}

pub fn recent_events(since_id: u64) -> Vec<FeedEvent> {
    bus().recent.lock().unwrap().0.iter().filter(|e| e.id > since_id).cloned().collect()
}

pub fn subscribe() -> broadcast::Receiver<FeedEvent> {
    bus().sender.subscribe()
}
