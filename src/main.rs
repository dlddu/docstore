use std::net::SocketAddr;
use std::sync::Arc;

use docstore::{api, auth, auth::BasicAuth, tenant::Tenants};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "/data".into());
    let listen: SocketAddr = std::env::var("LISTEN_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:9200".into())
        .parse()?;
    let auth = BasicAuth::from_vars(|name| std::env::var_os(name))?;

    let started = std::time::Instant::now();
    let tenants = Tenants::open(&data_dir)?;
    for (tenant, usage) in tenants.list()? {
        tracing::info!(
            tenant,
            indices = usage.indices,
            docs = usage.docs,
            databases = usage.databases.len(),
            "tenant loaded"
        );
    }
    tracing::info!(
        data_dir,
        load_ms = started.elapsed().as_millis() as u64,
        "store loaded"
    );

    let mut app = api::router_with_tenants(Arc::new(tenants));
    match auth {
        Some(auth) => {
            app = auth::protect(app, auth);
            tracing::info!("basic auth required");
        }
        None => tracing::warn!("no credential configured, serving anyone who can connect"),
    }

    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(%listen, "listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}
