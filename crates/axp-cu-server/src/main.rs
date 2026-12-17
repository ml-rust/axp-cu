//! AXP computer-use bridge server for desktop and OSWorld environments.
//!
//! Exposes a configured computer-use backend over the AXP transport layer.
mod a11y_cache;
mod backend;
mod channel;
mod coherence;
mod crop;
mod doctor;
mod media;
mod provider;
mod state;
#[cfg(feature = "video-h264")]
mod video;
mod ws;

use std::net::SocketAddr;
use std::sync::Arc;

use crate::backend::{BackendArg, CuBackend};
use axp_core::{AxpRuntime, ProviderRegistry};
use axp_cu_core::{A11yReader, InputInjector, ScreenCapture};
use axp_transport::{AppState, ServerPolicy};
use clap::{Args as ClapArgs, Parser, Subcommand};
use tokio::net::TcpListener;

use crate::a11y_cache::A11yCache;
use crate::media::MediaCache;
use crate::provider::{build_cu_provider_with_options, build_plugin_registry};
use crate::state::{DesktopA11yProvider, DesktopSceneProvider};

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

#[derive(Subcommand, Debug, PartialEq, Eq)]
enum Command {
    /// Check host environment, backend capture readiness, and remediation hints
    Doctor(DoctorArgs),
}

#[derive(ClapArgs, Debug, PartialEq, Eq)]
struct DoctorArgs {
    /// Output diagnostic report as JSON
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "axp-cu-server",
    about = "AXP bridge server for desktop and OSWorld environments"
)]
struct Args {
    /// Computer-use backend to use
    #[arg(long, value_enum, default_value_t = BackendArg::Auto, global = true)]
    backend: BackendArg,

    /// OSWorld guest VM HTTP server URL
    #[arg(long, global = true)]
    vm_url: Option<String>,

    /// TCP address to listen on
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: SocketAddr,

    /// Layer-3 plugins to enable (repeatable; supported: office, browser, voice)
    #[arg(long = "plugin", value_name = "NAME")]
    plugins: Vec<String>,

    /// Validate mutating actions without executing them on the backend
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// Optional directory containing PP-OCRv6 model files for desktop://scene OCR fallback (or AXP_CU_OCR_MODELS_DIR env)
    #[arg(long, value_name = "DIR")]
    ocr_models_dir: Option<std::path::PathBuf>,

    /// OCR model tier when --ocr-models-dir is set (tiny or small)
    #[arg(long, default_value = "tiny", value_name = "TIER")]
    ocr_tier: String,

    #[command(subcommand)]
    command: Option<Command>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if let Some(Command::Doctor(doctor_args)) = args.command {
        return doctor::run(args.backend, args.vm_url.as_deref(), doctor_args.json).await;
    }

    let backend = Arc::new(CuBackend::resolve(
        args.backend,
        args.vm_url.as_deref(),
        std::env::consts::OS,
    )?);

    let plugin_registry = build_plugin_registry(&args.plugins)?;
    let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
    let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
    let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
    let cu_provider = Arc::new(build_cu_provider_with_options(
        Arc::clone(&backend),
        &plugin_registry,
        Some(Arc::clone(&media_cache)),
        Some(Arc::clone(&a11y_cache)),
        args.dry_run,
    )?);

    runtime.register_provider(cu_provider)?;

    let resolved_ocr_dir = args
        .ocr_models_dir
        .clone()
        .or_else(|| std::env::var_os("AXP_CU_OCR_MODELS_DIR").map(std::path::PathBuf::from));
    let ocr_engine: Option<Arc<dyn axp_cu_reactive::OcrEngine>> = if let Some(models_dir) =
        resolved_ocr_dir.as_ref()
    {
        let tier = match args.ocr_tier.as_str() {
            "tiny" => axp_cu_reactive::QppOcrTier::Tiny,
            "small" => axp_cu_reactive::QppOcrTier::Small,
            other => {
                return Err(
                    format!("invalid --ocr-tier '{other}': expected 'tiny' or 'small'").into(),
                );
            }
        };
        let engine = axp_cu_reactive::QppOcrEngine::new(axp_cu_reactive::QppOcrConfig {
            models_dir: models_dir.clone(),
            tier,
            ..Default::default()
        })
        .map_err(|e| {
            format!(
                "failed to load OCR models from {}: {e}",
                models_dir.display()
            )
        })?;
        eprintln!(
            "axp-cu-server loaded QppOcrEngine (tier={}, dir={})",
            args.ocr_tier,
            models_dir.display()
        );
        Some(Arc::new(engine))
    } else {
        None
    };

    let scene_provider = Arc::new(DesktopSceneProvider::new(
        Arc::clone(&backend),
        Arc::clone(&media_cache),
        Arc::clone(&a11y_cache),
        ocr_engine,
    ));
    let a11y_provider = Arc::new(
        DesktopA11yProvider::new(Arc::clone(&a11y_cache))
            .with_scene(scene_provider)
            .with_monitors(Arc::clone(&backend) as Arc<dyn ScreenCapture>),
    );
    runtime.state().register_provider("desktop", a11y_provider);

    let (a11y_tx, mut a11y_rx) = tokio::sync::mpsc::channel(64);
    let _a11y_sub = match backend.subscribe_a11y_events(a11y_tx) {
        Ok(Some(sub)) => {
            let push_cache = Arc::clone(&a11y_cache);
            tokio::spawn(async move {
                const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(120);
                const COOLDOWN: std::time::Duration = std::time::Duration::from_millis(450);

                while a11y_rx.recv().await.is_some() {
                    // Coalesce bursty events with a 120 ms trailing debounce.
                    loop {
                        tokio::select! {
                            biased;
                            recv = a11y_rx.recv() => {
                                if recv.is_none() {
                                    return;
                                }
                            }
                            () = tokio::time::sleep(DEBOUNCE) => break,
                        }
                    }

                    if push_cache.is_refreshing() {
                        continue;
                    }
                    if let Some(last) = push_cache.last_refresh_completed()
                        && last.elapsed() < COOLDOWN
                    {
                        continue;
                    }

                    push_cache.invalidate();
                    let _ = push_cache.get_or_refresh().await;
                }
            });
            Some(sub)
        }
        Ok(None) | Err(_) => None,
    };

    let policy = ServerPolicy {
        allow_dev_none: true,
        allow_in_process_providers: true,
        ..Default::default()
    };

    let app_state = AppState::with_runtime(runtime).try_with_policy(policy)?;
    let ws_state = ws::WsSessionState {
        app_state: app_state.clone(),
        media_cache: Arc::clone(&media_cache),
        a11y_cache: Arc::clone(&a11y_cache),
        backend: Arc::clone(&backend),
    };
    let channel_state = channel::ChannelState {
        app_state: app_state.clone(),
        media_cache: Arc::clone(&media_cache),
        a11y_cache: Arc::clone(&a11y_cache),
        backend: Arc::clone(&backend),
    };
    let router = axp_transport::build_router(app_state.clone())
        .merge(media::media_router(Arc::clone(&media_cache)))
        .merge(ws::ws_router(ws_state))
        .merge(channel::channel_router(channel_state));

    let listener = TcpListener::bind(args.listen).await?;
    eprintln!(
        "axp-cu-server listening on {} (backend: {})",
        args.listen,
        backend.label()
    );

    let shutdown_backend = Arc::clone(&backend);
    axum::serve(NoDelayTcpListener(listener), router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = shutdown_backend.release_all_inputs().await;
            app_state.runtime.shutdown();
        })
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_server_flags_without_subcommand() {
        let args = Args::try_parse_from([
            "axp-cu-server",
            "--backend",
            "auto",
            "--plugin",
            "browser",
            "--dry-run",
        ])
        .expect("parse server flags");

        assert_eq!(args.backend, BackendArg::Auto);
        assert_eq!(args.plugins, vec!["browser".to_string()]);
        assert!(args.dry_run);
        assert!(args.command.is_none());
    }

    #[test]
    fn cli_parses_doctor_subcommand_with_json_and_global_flags() {
        let doctor_json =
            Args::try_parse_from(["axp-cu-server", "doctor", "--json"]).expect("parse doctor");
        assert_eq!(doctor_json.backend, BackendArg::Auto);
        assert_eq!(
            doctor_json.command,
            Some(Command::Doctor(DoctorArgs { json: true }))
        );

        let doctor_osworld =
            Args::try_parse_from(["axp-cu-server", "--backend", "osworld", "doctor"])
                .expect("parse global backend before doctor");
        assert_eq!(doctor_osworld.backend, BackendArg::Osworld);
        assert_eq!(
            doctor_osworld.command,
            Some(Command::Doctor(DoctorArgs { json: false }))
        );

        let doctor_after = Args::try_parse_from([
            "axp-cu-server",
            "doctor",
            "--backend",
            "osworld",
            "--vm-url",
            "http://127.0.0.1:5000",
            "--json",
        ])
        .expect("parse global flags after doctor");
        assert_eq!(doctor_after.backend, BackendArg::Osworld);
        assert_eq!(
            doctor_after.vm_url.as_deref(),
            Some("http://127.0.0.1:5000")
        );
        assert_eq!(
            doctor_after.command,
            Some(Command::Doctor(DoctorArgs { json: true }))
        );
    }
}
