//! Read a snapshot from a supervised component, then stop the local daemon.

use std::time::Duration;

use anyhow::Context;
use senated::{Assembly, SenatedConfig, component_fn};
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = SenatedConfig::from_toml_str(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
name = "demo"

[roster]
speaker = "senator::alice"

[[roster.principals]]
handle = "alice"

[[tokens]]
person = "alice"
token = "example-only"
"#,
    )?;

    // The supervisor can start the component again, so each run gets a sender.
    let (tx, mut rx) = mpsc::channel(1);
    let snapshot = component_fn("snapshot", move |ctx| {
        let tx = tx.clone();
        async move {
            let count = ctx.hub.committees().await?.len();
            tx.send(count).await?;
            ctx.shutdown.cancelled().await;
            Ok(())
        }
    });

    let daemon = Assembly::new(config)
        .without_speaker()
        .component(snapshot)
        .start()
        .await?;

    let result = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    daemon.shutdown().await?;
    let count = result
        .context("snapshot timed out")?
        .context("component stopped")?;
    println!("Committees with events: {count}");
    Ok(())
}
