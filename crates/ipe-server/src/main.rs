mod l7_edge;
mod runtime;
mod strict_json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--l7-edge") {
        let bind: std::net::SocketAddr =
            args.next().unwrap_or_else(|| "127.0.0.1:18080".to_owned()).parse()?;
        let db_path =
            std::env::var("IPE_L7_DB_PATH").unwrap_or_else(|_| "/tmp/ipe-l7-edge-db".to_owned());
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
