//! Independent preset plugin implementation; only the wire contract is shared.
pub mod assets;
mod document_viewer;
mod login_limiter;
mod preview;
mod strict_json;
mod transport;
mod venv;

pub async fn run() -> anyhow::Result<()> {
    transport::run_cli(assets::ASSETS).await
}
