//! AXP computer-use bridge server for desktop and OSWorld environments.
//!
//! Exposes a configured computer-use backend over the AXP transport layer.
mod a11y_cache;
mod backend;
mod coherence;
mod media;
mod provider;
mod state;

use std::net::SocketAddr;
use std::sync::Arc;

use crate::backend::{BackendArg, CuBackend};
use axp_core::{AxpRuntime, ProviderRegistry};
use axp_transport::{AppState, ServerPolicy};
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::a11y_cache::A11yCache;
use crate::media::MediaCache;
use crate::provider::{build_cu_provider_with_plugins_and_cache, build_plugin_registry};
use crate::state::DesktopA11yProvider;

struct NoDelayTcpListener(TcpListener);

impl axum::serve::Listener for NoDelayTcpListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, addr) = axum::serve::Listener::accept(&mut self.0).await;
        let _ = io.set_nodelay(true);
        (io, addr)
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "axp-cu-server",
    about = "AXP bridge server for OSWorld guest VM"
)]
struct Args {
    /// Computer-use backend to use
    #[arg(long, value_enum, default_value_t = BackendArg::Auto)]
    backend: BackendArg,

    /// OSWorld guest VM HTTP server URL
    #[arg(long)]
    vm_url: Option<String>,

    /// TCP address to listen on
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: SocketAddr,

    /// Layer-3 plugins to enable (repeatable; supported: office)
    #[arg(long = "plugin", value_name = "NAME")]
    plugins: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let backend = Arc::new(CuBackend::resolve(
        args.backend,
        args.vm_url.as_deref(),
        std::env::consts::OS,
    )?);

    let plugin_registry = build_plugin_registry(&args.plugins)?;
    let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
    let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
    let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
    let cu_provider = Arc::new(build_cu_provider_with_plugins_and_cache(
        Arc::clone(&backend),
        &plugin_registry,
        Some(Arc::clone(&media_cache)),
        Some(Arc::clone(&a11y_cache)),
    )?);
    runtime.register_provider(cu_provider)?;

    let a11y_provider = Arc::new(DesktopA11yProvider::new(Arc::clone(&a11y_cache)));
    runtime.state().register_provider("desktop", a11y_provider);

    let policy = ServerPolicy {
        allow_dev_none: true,
        allow_in_process_providers: true,
        ..Default::default()
    };

    let app_state = AppState::with_runtime(runtime).try_with_policy(policy)?;
    let router = axp_transport::build_router(app_state.clone())
        .merge(media::media_router(Arc::clone(&media_cache)));

    let listener = TcpListener::bind(args.listen).await?;
    eprintln!(
        "axp-cu-server listening on {} (backend: {})",
        args.listen,
        backend.label()
    );

    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(());
    });

    axum::serve(NoDelayTcpListener(listener), router)
        .with_graceful_shutdown(async move {
            let _ = rx.await;
            app_state.runtime.shutdown();
        })
        .await?;

    Ok(())
}
