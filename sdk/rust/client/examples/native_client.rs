use rfrp_client::NativeClient;
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .unwrap_or_else(|| "native_client.toml".into());
    let client = NativeClient::start(path).await?;

    // Registration and reconnects happen in the background. Report changes only.
    let mut refresh = tokio::time::interval(Duration::from_secs(1));
    let mut previous = String::new();
    let stop = tokio::signal::ctrl_c();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            result = &mut stop => {
                result?;
                return client.close().await;
            }
            _ = refresh.tick() => {
                let status = client.status();
                let mut summary = format!("Client {}", status["phase"].as_str().unwrap_or("unknown"));
                if let Some(services) = status["services"].as_array() {
                    for row in services {
                        let name = row["name"].as_str().unwrap_or("-");
                        let addr = row["remote_addr"].as_str().unwrap_or("-");
                        let state = row["status"].as_str().unwrap_or("unknown");
                        summary.push_str(&format!("\n  {name} {addr} {state}"));
                        if let Some(err) = row["err"].as_str().filter(|s| !s.is_empty()) {
                            summary.push_str(&format!(" ({err})"));
                        }
                    }
                }
                if summary != previous {
                    println!("{summary}");
                    previous = summary;
                }
            }
        }
    }
}
