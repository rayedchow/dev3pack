//! A minimal client for the dstack guest agent, the service inside a
//! Phala/dstack confidential VM that derives keys from the app's identity and
//! produces TDX quotes. Same endpoints and payloads as `@phala/dstack-sdk`
//! (`DstackClient`, v0.5): JSON `POST /GetKey`, `/GetQuote`, `/Info` and
//! `/Version` over the agent's unix socket, or over HTTP when
//! `DSTACK_SIMULATOR_ENDPOINT` points at the simulator.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Where the guest agent listens, in the order the SDK looks.
const SOCKET_PATHS: &[&str] =
    &["/var/run/dstack.sock", "/run/dstack.sock", "/var/run/dstack/dstack.sock", "/run/dstack/dstack.sock"];

/// Algorithms every guest agent supports; anything else needs the `Version` RPC (OS >= 0.5.7).
const SECP256K1_ALGORITHMS: &[&str] = &["secp256k1", "k256", ""];

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct DstackClient {
    endpoint: String,
}

impl DstackClient {
    /// Connects to `DSTACK_SIMULATOR_ENDPOINT` if set, else the first guest-agent socket that exists.
    pub fn new() -> anyhow::Result<Self> {
        let endpoint = match std::env::var("DSTACK_SIMULATOR_ENDPOINT").ok().filter(|v| !v.is_empty()) {
            Some(sim) => {
                tracing::warn!("Using simulator endpoint: {sim}");
                sim
            }
            None => SOCKET_PATHS.iter().find(|p| Path::new(p).exists()).unwrap_or(&SOCKET_PATHS[0]).to_string(),
        };
        if endpoint.starts_with('/') && !Path::new(&endpoint).exists() {
            bail!("Unix socket file {endpoint} does not exist");
        }
        Ok(Self { endpoint })
    }

    /// Derives a key from the app's identity. Returns the raw key bytes.
    pub async fn get_key(&self, path: &str, purpose: &str, algorithm: &str) -> anyhow::Result<Vec<u8>> {
        self.ensure_algorithm_supported(algorithm).await?;
        let result = self.rpc("/GetKey", &json!({ "path": path, "purpose": purpose, "algorithm": algorithm })).await?;
        let key = result["key"].as_str().ok_or_else(|| anyhow!("GetKey: no key in response"))?;
        hex::decode(key).context("GetKey: key is not hex")
    }

    /// A TDX quote over up to 64 bytes of report data. Returns the quote as hex.
    pub async fn get_quote(&self, report_data: &[u8]) -> anyhow::Result<String> {
        if report_data.len() > 64 {
            bail!("Report data is too large, it should be less than 64 bytes.");
        }
        let result = self.rpc("/GetQuote", &json!({ "report_data": hex::encode(report_data) })).await?;
        if let Some(err) = result.get("error") {
            bail!("{}", err.as_str().map(str::to_string).unwrap_or_else(|| err.to_string()));
        }
        result["quote"].as_str().map(str::to_string).ok_or_else(|| anyhow!("GetQuote: no quote in response"))
    }

    /// App info: `app_id`, `compose_hash`, `tcb_info` (parsed from its JSON string), ...
    pub async fn info(&self) -> anyhow::Result<Value> {
        let mut result = self.rpc("/Info", &json!({})).await?;
        if let Some(tcb) = result.get("tcb_info").and_then(Value::as_str) {
            result["tcb_info"] = serde_json::from_str(tcb).unwrap_or(Value::Null);
        }
        Ok(result)
    }

    pub async fn version(&self) -> anyhow::Result<Value> {
        self.rpc("/Version", &json!({})).await
    }

    async fn ensure_algorithm_supported(&self, algorithm: &str) -> anyhow::Result<()> {
        if SECP256K1_ALGORITHMS.contains(&algorithm) {
            return Ok(());
        }
        self.version().await.map(|_| ()).map_err(|_| {
            anyhow!("algorithm \"{algorithm}\" is not supported: OS version too old (Version RPC unavailable)")
        })
    }

    async fn rpc(&self, path: &str, payload: &Value) -> anyhow::Result<Value> {
        let body = payload.to_string();
        let call = async {
            if self.endpoint.starts_with("http://") || self.endpoint.starts_with("https://") {
                let url = format!("{}{path}", self.endpoint.trim_end_matches('/'));
                let res = reqwest::Client::new()
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("User-Agent", "dstack-sdk-rust/modelmon")
                    .body(body)
                    .send()
                    .await?;
                let text = res.text().await?;
                serde_json::from_str(&text).map_err(|_| anyhow!("failed to parse response"))
            } else {
                unix_post(&self.endpoint, path, &body).await
            }
        };
        tokio::time::timeout(DEFAULT_TIMEOUT, call).await.map_err(|_| anyhow!("request timed out"))?
    }
}

/// One HTTP/1.1 POST over a unix socket, the way the SDK writes it by hand.
#[cfg(unix)]
async fn unix_post(socket: &str, path: &str, body: &str) -> anyhow::Result<Value> {
    let mut stream =
        tokio::net::UnixStream::connect(socket).await.with_context(|| format!("connecting to {socket}"))?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let body = http_body(&raw)?;
    serde_json::from_slice(&body).map_err(|_| anyhow!("failed to parse response"))
}

#[cfg(not(unix))]
async fn unix_post(_socket: &str, _path: &str, _body: &str) -> anyhow::Result<Value> {
    bail!("dstack sockets need a unix host")
}

/// Extracts the body of a raw HTTP/1.1 response (Content-Length or chunked).
fn http_body(raw: &[u8]) -> anyhow::Result<Vec<u8>> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("malformed HTTP response"))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_lowercase();
    let rest = &raw[split + 4..];
    let header = |name: &str| {
        head.lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim() == name).map(|(_, v)| v.trim().to_string()))
    };
    if header("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        let mut out = Vec::new();
        let mut i = 0;
        loop {
            let line_end = rest[i..].windows(2).position(|w| w == b"\r\n").ok_or_else(|| anyhow!("bad chunk"))? + i;
            let size_text = String::from_utf8_lossy(&rest[i..line_end]);
            let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)?;
            if size == 0 {
                return Ok(out);
            }
            let start = line_end + 2;
            out.extend_from_slice(rest.get(start..start + size).ok_or_else(|| anyhow!("truncated chunk"))?);
            i = start + size + 2;
        }
    }
    match header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        Some(n) => Ok(rest[..n.min(rest.len())].to_vec()),
        None => Ok(rest.to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::http_body;

    #[test]
    fn parses_bodies() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\r\n{\"a\":1}";
        assert_eq!(http_body(raw).unwrap(), b"{\"a\":1}");
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(http_body(chunked).unwrap(), b"{\"a\":1}");
    }
}
