mod l7_edge;
mod runtime;

use clap::Parser;

#[derive(Parser)]
#[command(name = "ipe-server", about = "IPE Policy Engine HTTP Server")]
struct Cli {
    /// Probe an HTTP health endpoint and exit 0 on 2xx.
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "http://127.0.0.1:9001/health",
        value_name = "URL"
    )]
    healthcheck: Option<String>,
    /// Run the L7 edge adapter listening on the given socket address.
    #[arg(long, num_args = 0..=1, default_missing_value = "127.0.0.1:18080", value_name = "ADDR")]
    l7_edge: Option<std::net::SocketAddr>,
    /// RocksDB path used by --l7-edge.
    #[arg(long, env = "IPE_L7_DB_PATH", default_value = "/tmp/ipe-l7-edge-db")]
    l7_db_path: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if let Some(target) = cli.healthcheck {
        let url = if target.contains("://") { target } else { format!("http://{target}") };
        let client =
            reqwest::Client::builder().timeout(std::time::Duration::from_secs(2)).build()?;
        let response = client.get(&url).send().await?;
        if response.status().is_success() {
            return Ok(());
        }
        return Err(format!("healthcheck failed: HTTP {}", response.status()).into());
    }
    if let Some(bind) = cli.l7_edge {
        let db_path = cli.l7_db_path;
        let kv_store = std::sync::Arc::new(
            tokio::task::spawn_blocking(move || ipe_core::runtime_facts::FactStore::open(&db_path))
                .await??,
        );
        let adj_store =
            std::sync::Arc::new(ipe_core::temporal_adjacency::TemporalAdjacencyStore::new());
        let adapter = l7_edge::L7EdgeAdapter::new(
            l7_edge::L7EdgeConfig::default(),
            kv_store,
            adj_store,
            Vec::new(),
        )?;
        adapter.serve(bind).await?;
        return Ok(());
    }
    runtime::run().await
}
