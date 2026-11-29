//! The Modélmon API server: `cargo run --bin modelmon-server` (port 8787 by default).

use modelmon_backend::{env::env, routes};
use tower_http::cors::CorsLayer;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let e = env();
    let app = routes::router().layer(CorsLayer::permissive());
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], e.port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("Modélmon API on http://localhost:{} (devnet RPC, program {})", e.port, e.program_id);
    axum::serve(listener, app).await?;
    Ok(())
}
