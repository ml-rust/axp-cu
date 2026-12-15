mod provider;
mod state;

use std::net::SocketAddr;
use std::sync::Arc;

use axp_core::{AxpRuntime, ProviderRegistry};
use axp_cu_osworld::OsWorldBackend;
use axp_transport::{AppState, ServerPolicy, serve_with_shutdown};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::provider::build_cu_provider;
use crate::state::DesktopA11yProvider;

#[derive(Parser, Debug)]
#[command(
    name = "axp-cu-server",
    about = "AXP bridge server for OSWorld guest VM"
)]
struct Args {
    /// OSWorld guest VM HTTP server URL
    #[arg(long, default_value = "http://127.0.0.1:5000")]
    vm_url: String,

    /// TCP address to listen on
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: SocketAddr,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let backend = Arc::new(OsWorldBackend::new(args.vm_url.clone())?);

    let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
    let cu_provider = Arc::new(build_cu_provider(Arc::clone(&backend))?);
    runtime.register_provider(cu_provider)?;

    let a11y_provider = Arc::new(DesktopA11yProvider::new(backend));
    runtime.state().register_provider("desktop", a11y_provider);

    let policy = ServerPolicy {
        allow_dev_none: true,
        allow_in_process_providers: true,
        ..Default::default()
    };

    let app_state = AppState::with_runtime(runtime).try_with_policy(policy)?;
    let listener = TcpListener::bind(args.listen).await?;
    eprintln!(
        "axp-cu-server listening on {} -> {}",
        args.listen, args.vm_url
    );

    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(());
    });

    serve_with_shutdown(listener, app_state, async move {
        let _ = rx.await;
    })
    .await?;

    Ok(())
}
