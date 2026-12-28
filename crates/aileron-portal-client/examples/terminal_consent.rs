use std::time::Duration;

use aileron_portal_client::{Client, ModelPortal};
use anyhow::{Context, Result};

const APP_ID: &str = "org.aileron.TerminalTest";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let client = Client::connect().await?;
    client.register_host_app(APP_ID).await?;
    let session = tokio::time::timeout(
        Duration::from_secs(10),
        client.create_session(ModelPortal::Language, "", "language.analyze", ""),
    )
    .await
    .context("Timed out waiting for the model portal")
    .and_then(|result| result)
    .with_context(|| {
        format!("Cannot open a session. Check access with: aileronctl permissions show {APP_ID} language.generate")
    })?;
    session.close().await
}
