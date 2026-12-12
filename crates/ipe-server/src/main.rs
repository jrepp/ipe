mod ipc;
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
    /// Run as an embedded NDJSON policy worker over stdin/stdout.
    #[arg(long, conflicts_with_all = ["healthcheck", "l7_edge", "unix_socket"])]
    stdio: bool,
    /// Run as a local NDJSON policy worker listening on a Unix domain socket.
    #[cfg(unix)]
    #[arg(long, value_name = "PATH", conflicts_with_all = ["healthcheck", "l7_edge", "stdio"])]
    unix_socket: Option<std::path::PathBuf>,
    /// Optional JSON bootstrap config file for --stdio or --unix-socket mode.
    #[arg(long, env = "IPE_IPC_CONFIG", value_name = "PATH")]
    ipc_config: Option<std::path::PathBuf>,
    /// Optional RocksDB directory for durable facts/policies in IPC mode.
    #[arg(long, env = "IPE_IPC_DB_PATH", value_name = "DIR")]
    ipc_db_path: Option<std::path::PathBuf>,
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
    if cli.stdio {
        let state = match cli.ipc_config.as_deref() {
            Some(path) => ipc::IpcState::from_config_file(path, cli.ipc_db_path).await?,
            None => ipc::IpcState::empty(),
        };
        ipc::serve_stdio(state).await?;
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(socket_path) = cli.unix_socket {
        let state = match cli.ipc_config.as_deref() {
            Some(path) => ipc::IpcState::from_config_file(path, cli.ipc_db_path).await?,
            None => ipc::IpcState::empty(),
        };
        ipc::serve_unix_socket(state, &socket_path).await?;
        return Ok(());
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
