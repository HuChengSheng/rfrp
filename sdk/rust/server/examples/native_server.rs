use anyhow::Context;
use rfrp_server::NativeGateway;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| "native_server.toml".into());
    let gateway = NativeGateway::load(path).await?;
    // Obtain handles before moving the gateway into its serving future.
    let observer = gateway.observer();
    if let Some(users) = gateway.users() {
        let (revision, enabled, disabled) = users.summary();
        println!("Accounts at revision {revision}: {enabled} enabled, {disabled} disabled");
    }

    tokio::select! {
        result = gateway.serve_network() => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            let status = observer.query("status", 0)?;
            let clients = status["clients"].as_u64().context("missing client count")?;
            let proxies = status["proxies"].as_u64().context("missing mapping count")?;
            println!("Stopping gateway with {clients} clients and {proxies} mappings");
            Ok(())
        }
    }
}
