use rfrp_server::Gateway;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| "frps.toml".into());
    let gateway = Gateway::load_frp(path).await?;
    let observer = gateway.observer();
    tokio::select! {
        result = gateway.serve_network() => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            println!("Gateway status: {}", observer.query("status", 0)?);
            Ok(())
        }
    }
}
