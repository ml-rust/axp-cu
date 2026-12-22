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

const VENDOR_PROFILE_DESKTOP: &str = "x-axp-cu.desktop";
const VENDOR_PROFILE_DESKTOP_VERSION: &str = "0.1";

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

    /// Minimum accepted AXP protocol version ("0.2.0" or "1.0.0")
    #[arg(
        long,
        default_value = axp_proto::PROTOCOL_VERSION_0_2,
        value_name = "VERSION"
    )]
    min_protocol_version: String,

    /// Enable the inbound MCP edge (/mcp) and expose desktop:// state resources
    #[arg(long, default_value_t = false)]
    mcp: bool,

    /// Enable in-process `code` jobs on AXP 1.x sessions
    #[arg(long, default_value_t = false)]
    allow_code_jobs: bool,

    /// Optional bearer token required on session.open (or AXP_BOOTSTRAP_TOKEN env)
    #[arg(long, value_name = "TOKEN")]
    bootstrap_token: Option<String>,

    /// Optional directory for durable AXP host state
    #[arg(long, value_name = "DIR")]
    state_dir: Option<std::path::PathBuf>,

    /// Durable host identifier bound to --state-dir
    #[arg(long, value_name = "ID")]
    host_id: Option<String>,

    /// Idle session timeout in seconds (0 disables idle expiry)
    #[arg(long, value_name = "SECS")]
    session_idle_timeout_secs: Option<u64>,

    /// Maximum number of concurrent open sessions
    #[arg(long = "max-sessions", value_name = "N")]
    max_sessions: Option<usize>,

    /// Allowed Host header values for non-loopback or proxied deployments (repeatable)
    #[arg(long = "allowed-host", value_name = "HOST")]
    allowed_hosts: Vec<String>,

    /// Allowed Origin header values for WebSocket upgrades (repeatable)
    #[arg(long = "channel-allowed-origin", value_name = "ORIGIN")]
    channel_allowed_origins: Vec<String>,

    /// Cap the capabilities any session can request (repeatable, e.g. `tool:screen_capture`)
    #[arg(long = "max-capability", value_name = "CAP")]
    max_capabilities: Vec<String>,

    /// Require pre-spawn approval before executing matching capabilities (repeatable, e.g. `tool:shell_exec`)
    #[arg(long = "approve", value_name = "CAP")]
    approve_capabilities: Vec<String>,

    /// Disable publishing a local discovery manifest on loopback
    #[arg(long, default_value_t = false)]
    no_local_discovery: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

fn default_cu_capabilities(
    provider: &axp_core::InProcessProvider,
) -> axp_core::Result<Vec<axp_proto::Capability>> {
    let index = axp_core::Provider::index(provider)?;
    Ok(index
        .into_iter()
        .map(|entry| axp_proto::Capability(format!("tool:{}", entry.name)))
        .collect())
}

fn resolve_bootstrap_token(args: &Args) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if let Some(raw) = args.bootstrap_token.as_deref() {
        if raw.trim().is_empty() {
            return Err("--bootstrap-token must not be empty or whitespace-only".into());
        }
        return Ok(Some(raw.to_owned()));
    }
    match std::env::var("AXP_BOOTSTRAP_TOKEN") {
        Ok(raw) if !raw.is_empty() => Ok(Some(raw)),
        _ => Ok(None),
    }
}

/// Requires a live session on `/media/*` when the operator configured a bootstrap token.
///
/// Without a token any client that can reach the listener may already open a session,
/// so tokenless loopback servers keep serving frames directly.
fn guard_media_routes(
    media_routes: axum::Router,
    app_state: &AppState,
    require_session: bool,
) -> axum::Router {
    if !require_session {
        return media_routes;
    }
    media_routes.layer(axum::middleware::from_fn_with_state(
        app_state.clone(),
        ws::session_guard_middleware,
    ))
}

fn build_server_policy(
    args: &Args,
    backend_label: &str,
    default_caps: &[axp_proto::Capability],
    bootstrap_token: Option<&str>,
) -> Result<ServerPolicy, Box<dyn std::error::Error>> {
    if !args.listen.ip().is_loopback() && bootstrap_token.is_none() {
        return Err(
            "non-loopback --listen requires --bootstrap-token or AXP_BOOTSTRAP_TOKEN".into(),
        );
    }

    let resolved_state_dir = match args.state_dir.as_ref() {
        Some(dir) => {
            if dir.as_os_str().is_empty() {
                return Err("--state-dir must not be empty".into());
            }
            let abs = if dir.is_absolute() {
                dir.clone()
            } else {
                std::env::current_dir()?.join(dir)
            };
            if abs
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(format!(
                    "--state-dir must not contain '..' components: {}",
                    dir.display()
                )
                .into());
            }
            Some(abs)
        }
        None => None,
    };

    // Advertise only the AXP profiles this server actually serves so L0
    // discovery omits unused artifact/terminal endpoints and sessions cannot
    // negotiate unsupported profiles.
    let mut enabled_profiles = vec![
        axp_proto::PROFILE_CORE.to_owned(),
        axp_proto::PROFILE_EXECUTION.to_owned(),
        axp_proto::PROFILE_STATE.to_owned(),
        VENDOR_PROFILE_DESKTOP.to_owned(),
    ];
    if args.allow_code_jobs {
        enabled_profiles.push(axp_proto::PROFILE_CODE.to_owned());
    }

    // Validate operator tool grants against unknown tool typos when
    // `default_caps` is populated (wildcards like `tool:*` are rejected
    // natively by `axp_core::RuntimeCapability::parse_str_strict`).
    let validate_operator_tool_grants =
        |flag: &str,
         raw_caps: &[String]|
         -> Result<Vec<axp_proto::Capability>, Box<dyn std::error::Error>> {
            let mut wire = Vec::with_capacity(raw_caps.len());
            for raw in raw_caps {
                let cap = axp_core::RuntimeCapability::parse_str_strict(raw)
                    .map_err(|e| format!("invalid {flag} `{raw}`: {e}"))?;
                if matches!(cap, axp_core::RuntimeCapability::Tool(_))
                    && !default_caps.is_empty()
                    && !default_caps.iter().any(|c| c.0 == *raw)
                {
                    return Err(format!(
                        "unknown tool capability `{raw}` in {flag}: not registered by this server"
                    )
                    .into());
                }
                wire.push(axp_proto::Capability(raw.clone()));
            }
            Ok(wire)
        };

    let max_wire = if args.max_capabilities.is_empty() {
        None
    } else {
        Some(validate_operator_tool_grants(
            "--max-capability",
            &args.max_capabilities,
        )?)
    };

    let approve_wire = if args.approve_capabilities.is_empty() {
        None
    } else {
        Some(validate_operator_tool_grants(
            "--approve",
            &args.approve_capabilities,
        )?)
    };

    // When --max-capability is set, cap default_caps to the permitted subset so
    // sessions opening with default capabilities (including --mcp auto-sessions)
    // succeed within the operator's ceiling instead of failing session.open.
    let effective_default_caps: Vec<axp_proto::Capability> = match max_wire.as_deref() {
        None => default_caps.to_vec(),
        Some(wire) => {
            let max_set =
                axp_core::CapabilitySet::from_wire_strict_indexed(wire, "--max-capability")?;
            let mut filtered = Vec::with_capacity(default_caps.len());
            for cap in default_caps {
                let parsed = axp_core::RuntimeCapability::parse_str_strict(&cap.0)?;
                if max_set.permits(&parsed) {
                    filtered.push(cap.clone());
                }
            }
            filtered
        }
    };

    let mut policy = ServerPolicy::default()
        .with_allow_dev_none(true)
        .with_allow_in_process_providers(true)
        .with_allow_workspace_resources(false)
        .with_default_workspace_empty()
        .with_default_sandbox_tier(axp_proto::EnforcementTier::DevNone)
        .with_default_capabilities_wire(&effective_default_caps)?
        .with_title("AXP Computer-Use Server")?
        .with_summary(format!("Desktop computer-use bridge ({backend_label})"))?
        .with_mcp_server_name("axp-cu")?
        .with_quickstart([
            format!(
                "POST / {{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.open\",\"params\":{{\"protocol_version\":\"1.0.0\",\"resources\":[],\"profiles\":{{\"{}\":[\"1.0\"],\"{}\":[\"1.0\"],\"{VENDOR_PROFILE_DESKTOP}\":[\"{VENDOR_PROFILE_DESKTOP_VERSION}\"]}}}}}} (omit sandbox_tier/capabilities to use server defaults)",
                axp_proto::PROFILE_EXECUTION,
                axp_proto::PROFILE_STATE,
            ),
            "POST / {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"axp.index\",\"params\":{}} (headers: Authorization: Bearer <cap_token>, x-axp-session-id: <session_id>)".to_owned(),
            "POST / {\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"axp.describe\",\"params\":{\"name\":\"<capability>\"}}".to_owned(),
            "POST / {\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"job.start\",\"params\":{\"kind\":\"capability\",\"name\":\"<capability>\",\"params\":{},\"wait_ms\":10000}} (stream SSE via GET /job/attach)".to_owned(),
            "POST / {\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"state.read\",\"params\":{\"uri\":\"desktop://scene\"}} (subscribe via GET /state/subscribe; live frames via GET /channel/desktop or GET /media/screen.jpg)".to_owned(),
        ])?
        .with_min_protocol_version(&args.min_protocol_version)
        .with_allow_code_jobs(args.allow_code_jobs)
        .with_mcp_edge(args.mcp)
        .with_mcp_expose_resources(args.mcp)
        .with_allow_unauthenticated_mcp_auto_session(
            args.mcp && bootstrap_token.is_none() && args.listen.ip().is_loopback(),
        )
        .try_with_allowed_hosts(&args.allowed_hosts)?
        .with_channel_allowed_origins(&args.channel_allowed_origins)
        .with_enabled_profiles(enabled_profiles)
        .with_vendor_profile_versions(VENDOR_PROFILE_DESKTOP, [VENDOR_PROFILE_DESKTOP_VERSION])
        .with_state_dir(resolved_state_dir);

    if let Some(host_id) = &args.host_id {
        let trimmed = host_id.trim();
        if trimmed.is_empty() {
            return Err("--host-id must not be empty or whitespace-only".into());
        }
        policy = policy.with_host_id(trimmed);
    }

    if let Some(secs) = args.session_idle_timeout_secs {
        if secs == 0 {
            policy = policy.with_session_idle_timeout(None);
        } else {
            policy = policy.with_session_idle_timeout(Some(std::time::Duration::from_secs(secs)));
        }
    }

    if let Some(max_sessions) = args.max_sessions {
        if max_sessions == 0 {
            return Err("--max-sessions must be greater than 0".into());
        }
        let capped_mcp = max_sessions.min(policy.max_mcp_sessions);
        policy = policy
            .with_max_sessions(max_sessions)
            .with_max_mcp_sessions(capped_mcp);
    }

    if let Some(wire) = max_wire {
        policy = policy.with_max_capabilities_wire(wire)?;
    }

    if let Some(wire) = approve_wire {
        policy = policy.with_approve_capabilities_wire(wire)?;
    }

    if let Some(token) = bootstrap_token {
        policy = policy.with_bootstrap_token(token)?;
    }

    Ok(policy)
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

    let default_caps = default_cu_capabilities(&cu_provider)?;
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

    let bootstrap_token = resolve_bootstrap_token(&args)?;
    let policy = build_server_policy(
        &args,
        backend.label(),
        &default_caps,
        bootstrap_token.as_deref(),
    )?;

    let app_state = AppState::with_runtime(runtime).try_with_policy(policy)?;
    if let Some(restored) = app_state.restored_state() {
        eprintln!(
            "axp-cu-server restored {} durable session(s)",
            restored.session_ids.len()
        );
    }
    app_state.init_windows_sandbox_if_needed().await;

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
    let allowed_hosts = Arc::new(app_state.policy.allowed_hosts.clone());
    let custom_routes = guard_media_routes(
        media::media_router_with_allowed_origins(
            Arc::clone(&media_cache),
            Arc::new(app_state.policy.channel_allowed_origins.clone()),
        ),
        &app_state,
        bootstrap_token.is_some(),
    )
    .merge(ws::ws_router(ws_state))
    .merge(channel::channel_router(channel_state))
    .layer(axum::middleware::from_fn_with_state(
        allowed_hosts,
        ws::host_guard_middleware,
    ));
    let router = axp_transport::build_router(app_state.clone()).merge(custom_routes);

    use axum::serve::ListenerExt as _;
    let listener = TcpListener::bind(args.listen).await?;
    let bound_addr = listener.local_addr()?;
    eprintln!(
        "axp-cu-server listening on {} (backend: {})",
        bound_addr,
        backend.label()
    );

    let _local_guard = if !args.no_local_discovery && bound_addr.ip().is_loopback() {
        match axp_transport::LocalEndpointGuard::publish(
            "axp-cu",
            bound_addr,
            &app_state.policy.base_path,
            bootstrap_token.clone(),
            Some(app_state.policy.title.clone()),
            &app_state.policy.min_protocol_version,
        ) {
            Ok(guard) => Some(guard),
            Err(err) => {
                eprintln!(
                    "axp-cu-server warning: failed to publish local discovery manifest: {err}"
                );
                None
            }
        }
    } else {
        None
    };

    let reaper_handle = app_state
        .policy
        .session_idle_timeout
        .filter(|d| !d.is_zero())
        .map(|idle_timeout| {
            let reaper_state = app_state.clone();
            let interval = (idle_timeout / 2).clamp(
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(60),
            );
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    reaper_state.reap_expired_sessions_async().await;
                }
            })
        });

    let listener = listener.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    let shutdown_backend = Arc::clone(&backend);
    let shutdown_state = app_state.clone();
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        let _ = shutdown_backend.release_all_inputs().await;
        shutdown_state.runtime.shutdown();
    })
    .await?;

    if let Some(handle) = reaper_handle {
        handle.abort();
        let _ = handle.await;
    }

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

    #[test]
    fn cli_parses_axp_v1_flags_and_builds_policy() {
        let args = Args::try_parse_from([
            "axp-cu-server",
            "--min-protocol-version",
            "1.0.0",
            "--mcp",
            "--allow-code-jobs",
            "--bootstrap-token",
            "secret-token-123",
            "--state-dir",
            "/tmp/axp-cu-state",
        ])
        .expect("parse AXP 1.0 flags");

        assert_eq!(args.min_protocol_version, "1.0.0");
        assert!(args.mcp);
        assert!(args.allow_code_jobs);
        assert_eq!(args.bootstrap_token.as_deref(), Some("secret-token-123"));
        assert_eq!(
            args.state_dir.as_deref(),
            Some(std::path::Path::new("/tmp/axp-cu-state"))
        );

        let token = resolve_bootstrap_token(&args).expect("resolve token");
        let policy =
            build_server_policy(&args, "test", &[], token.as_deref()).expect("build server policy");
        assert_eq!(policy.min_protocol_version, "1.0.0");
        assert!(policy.mcp_enabled);
        assert!(policy.mcp_expose_resources);
        assert!(policy.allow_code_jobs);
        assert!(policy.allow_dev_none);
        assert!(policy.allow_in_process_providers);
        assert_eq!(policy.title, "AXP Computer-Use Server");
    }

    #[test]
    fn cli_parses_max_capability_and_approve_flags_and_validates_strictly() {
        let default_caps = vec![
            axp_proto::Capability("tool:screen_capture".to_owned()),
            axp_proto::Capability("tool:ui_click".to_owned()),
            axp_proto::Capability("tool:shell_exec".to_owned()),
        ];
        let args = Args::try_parse_from([
            "axp-cu-server",
            "--max-capability",
            "tool:screen_capture",
            "--max-capability",
            "tool:ui_click",
            "--approve",
            "tool:ui_click",
        ])
        .expect("parse --max-capability and --approve");

        let policy = build_server_policy(&args, "test", &default_caps, None)
            .expect("build capped policy with approval gate");
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("apply policy to AppState");
        assert!(app_state.policy.title == "AXP Computer-Use Server");

        // Bare tool names without `tool:` prefix must be rejected at startup.
        let bad_max = Args::try_parse_from(["axp-cu-server", "--max-capability", "ui_click"])
            .expect("parse bare max-capability");
        assert!(build_server_policy(&bad_max, "test", &default_caps, None).is_err());

        let bad_approve = Args::try_parse_from(["axp-cu-server", "--approve", "ui_click"])
            .expect("parse bare approve");
        assert!(build_server_policy(&bad_approve, "test", &default_caps, None).is_err());

        // Unsupported wildcards and unknown tool typos must fail loudly at startup.
        let wild_approve = Args::try_parse_from(["axp-cu-server", "--approve", "tool:*"])
            .expect("parse wildcard approve");
        assert!(build_server_policy(&wild_approve, "test", &default_caps, None).is_err());

        let typo_approve = Args::try_parse_from(["axp-cu-server", "--approve", "tool:shell_exc"])
            .expect("parse typo approve");
        assert!(build_server_policy(&typo_approve, "test", &default_caps, None).is_err());

        let typo_max =
            Args::try_parse_from(["axp-cu-server", "--max-capability", "tool:nonexistent"])
                .expect("parse typo max-capability");
        assert!(build_server_policy(&typo_max, "test", &default_caps, None).is_err());
    }

    #[tokio::test]
    async fn max_capability_approval_gate_and_mcp_annotations_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let backend = Arc::new(
            CuBackend::resolve(BackendArg::Auto, None, std::env::consts::OS).expect("backend"),
        );
        let plugins = axp_cu_core::PluginRegistry::new();
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let cu_provider = Arc::new(
            build_cu_provider_with_options(Arc::clone(&backend), &plugins, None, None, true)
                .expect("provider"),
        );
        let default_caps = default_cu_capabilities(&cu_provider).expect("default caps");
        runtime.register_provider(cu_provider).expect("register");

        let args = Args::try_parse_from([
            "axp-cu-server",
            "--min-protocol-version",
            "1.0.0",
            "--mcp",
            "--max-capability",
            "tool:screen_capture",
            "--max-capability",
            "tool:ui_click",
            "--approve",
            "tool:ui_click",
        ])
        .expect("parse args");
        let policy = build_server_policy(&args, "stub", &default_caps, None).expect("policy");
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("app state");
        let router = axp_transport::build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        async fn post_rpc(
            addr: SocketAddr,
            path: &str,
            extra_headers: &str,
            body: &str,
        ) -> (u16, Option<String>, serde_json::Value) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let req = format!(
                "POST {path} HTTP/1.1\r\n\
                 Host: 127.0.0.1:{}\r\n\
                 Content-Type: application/json\r\n\
                 Accept: application/json\r\n\
                 {extra_headers}\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                addr.port(),
                body.len()
            );
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let raw = String::from_utf8(buf).expect("utf8");
            let (head, body_str) = raw.split_once("\r\n\r\n").expect("http separator");
            let status = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .expect("status");
            let mcp_session = head.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("mcp-session-id") {
                    Some(v.trim().to_string())
                } else {
                    None
                }
            });
            let json = serde_json::from_str(body_str).expect("json body");
            (status, mcp_session, json)
        }

        // 1. session.open requesting out-of-ceiling tool:shell_exec is denied.
        let denied_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none",
                "capabilities": ["tool:shell_exec"]
            }
        })
        .to_string();
        let (_, _, denied) = post_rpc(addr, "/", "", &denied_body).await;
        assert!(
            denied.get("error").is_some(),
            "out-of-ceiling session.open must fail: {denied}"
        );

        // 2. session.open with omitted capabilities succeeds with capped default subset.
        let open_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none"
            }
        })
        .to_string();
        let (_, _, opened) = post_rpc(addr, "/", "", &open_body).await;
        let session_id = opened["result"]["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();
        let cap_token = opened["result"]["cap_token"]
            .as_str()
            .expect("cap_token")
            .to_string();

        // 3. job.start for --approve-gated tool:ui_click pauses in awaiting_approval,
        //    then completes after job.respond with decision=approve.
        let start_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "job.start",
            "params": {
                "session_id": session_id,
                "cap_token": cap_token,
                "kind": "capability",
                "name": "ui_click",
                "params": { "x": 10, "y": 20 },
                "wait_ms": 5000
            }
        })
        .to_string();
        let (_, _, started) = post_rpc(addr, "/", "", &start_body).await;
        assert_eq!(
            started["result"]["status"]["status"], "awaiting_approval",
            "expected awaiting_approval: {started}"
        );
        let job_id = started["result"]["job_id"].as_str().expect("job_id");
        let approval_id = started["result"]["status"]["approval_id"]
            .as_str()
            .expect("approval_id");

        let respond_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "job.respond",
            "params": {
                "session_id": session_id,
                "cap_token": cap_token,
                "job_id": job_id,
                "approval_id": approval_id,
                "decision": "approve"
            }
        })
        .to_string();
        let (_, _, responded) = post_rpc(addr, "/", "", &respond_body).await;
        assert!(
            responded.get("error").is_none(),
            "job.respond should succeed: {responded}"
        );

        // 4. /mcp tools/list reflects CapabilityAnnotations (readOnlyHint / destructiveHint).
        let mcp_init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0.1.0" }
            }
        })
        .to_string();
        let (st, mcp_sid, _) = post_rpc(
            addr,
            "/mcp",
            "MCP-Protocol-Version: 2025-06-18\r\n",
            &mcp_init,
        )
        .await;
        assert_eq!(st, 200);
        let mcp_sid = mcp_sid.expect("Mcp-Session-Id");

        let mcp_list = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/list",
            "params": {}
        })
        .to_string();
        let (_, _, tools_resp) = post_rpc(
            addr,
            "/mcp",
            &format!("MCP-Protocol-Version: 2025-06-18\r\nMcp-Session-Id: {mcp_sid}\r\n"),
            &mcp_list,
        )
        .await;
        let tools = tools_resp["result"]["tools"]
            .as_array()
            .expect("tools array");
        let capture = tools
            .iter()
            .find(|t| t["name"] == "screen_capture")
            .expect("screen_capture tool");
        assert_eq!(capture["annotations"]["readOnlyHint"], true);
        assert_eq!(capture["annotations"]["destructiveHint"], false);

        let click = tools
            .iter()
            .find(|t| t["name"] == "ui_click")
            .expect("ui_click tool");
        assert_eq!(click["annotations"]["readOnlyHint"], false);
        assert_eq!(click["annotations"]["destructiveHint"], true);

        server.abort();
    }

    #[tokio::test]
    async fn axp_v1_policy_rejects_v02_when_min_protocol_is_1_0() {
        let args = Args::try_parse_from(["axp-cu-server", "--min-protocol-version", "1.0.0"])
            .expect("parse args");
        let policy = build_server_policy(&args, "test", &[], None).expect("policy");
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("app state");
        let router = axp_transport::build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        async fn http_json(
            addr: SocketAddr,
            method: &str,
            path: &str,
            body: Option<&str>,
        ) -> serde_json::Value {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let payload = body.unwrap_or("");
            let req = if body.is_some() {
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            } else {
                format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
            };
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let raw = String::from_utf8(buf).expect("utf8");
            let (_, body_str) = raw.split_once("\r\n\r\n").expect("http separator");
            serde_json::from_str(body_str).expect("json body")
        }

        // Discovery advertises 1.0.0 and omits 0.2.0.
        let disc = http_json(addr, "GET", "/", None).await;
        let versions = disc["supported_versions"].as_array().expect("versions");
        assert!(versions.iter().any(|v| v == "1.0.0"));
        assert!(!versions.iter().any(|v| v == "0.2.0"));
        assert_eq!(disc["title"], "AXP Computer-Use Server");

        // 0.2.0 session.open is refused when min_protocol_version = 1.0.0.
        let v02_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session.open",
            "params": {
                "protocol_version": "0.2.0",
                "sandbox_tier": "dev-none",
                "capabilities": []
            }
        })
        .to_string();
        let v02_json = http_json(addr, "POST", "/", Some(&v02_body)).await;
        assert!(
            v02_json.get("error").is_some(),
            "expected 0.2.0 rejection: {v02_json}"
        );

        // 1.0.0 session.open succeeds with empty resources (default_workspace_empty).
        let v10_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none",
                "capabilities": []
            }
        })
        .to_string();
        let v10_json = http_json(addr, "POST", "/", Some(&v10_body)).await;
        assert!(
            v10_json["result"]["session_id"].is_string(),
            "expected 1.0.0 session_id: {v10_json}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn mcp_auto_session_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let backend = Arc::new(
            CuBackend::resolve(BackendArg::Auto, None, std::env::consts::OS).expect("backend"),
        );
        let plugin_registry = build_plugin_registry(&[]).expect("plugins");
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let cu_provider = Arc::new(
            build_cu_provider_with_options(
                Arc::clone(&backend),
                &plugin_registry,
                Some(Arc::clone(&media_cache)),
                Some(Arc::clone(&a11y_cache)),
                true,
            )
            .expect("cu provider"),
        );
        let default_caps = default_cu_capabilities(&cu_provider).expect("default caps");
        runtime
            .register_provider(cu_provider)
            .expect("register cu provider");

        let scene_provider = Arc::new(DesktopSceneProvider::new(
            Arc::clone(&backend),
            Arc::clone(&media_cache),
            Arc::clone(&a11y_cache),
            None,
        ));
        let a11y_provider = Arc::new(
            DesktopA11yProvider::new(Arc::clone(&a11y_cache))
                .with_scene(scene_provider)
                .with_monitors(Arc::clone(&backend) as Arc<dyn ScreenCapture>),
        );
        runtime.state().register_provider("desktop", a11y_provider);

        let args =
            Args::try_parse_from(["axp-cu-server", "--min-protocol-version", "1.0.0", "--mcp"])
                .expect("parse args");
        let policy =
            build_server_policy(&args, backend.label(), &default_caps, None).expect("build policy");
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("app state");
        let router = axp_transport::build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        async fn post_mcp(
            addr: SocketAddr,
            session_id: Option<&str>,
            body: &str,
        ) -> (u16, Option<String>, serde_json::Value) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let session_hdr = session_id
                .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST /mcp HTTP/1.1\r\n\
                 Host: 127.0.0.1:{}\r\n\
                 Content-Type: application/json\r\n\
                 Accept: application/json\r\n\
                 MCP-Protocol-Version: 2025-06-18\r\n\
                 {session_hdr}\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                addr.port(),
                body.len()
            );
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let raw = String::from_utf8(buf).expect("utf8");
            let (head, body_str) = raw.split_once("\r\n\r\n").expect("http separator");
            let status = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .expect("status");
            let mcp_session = head.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("mcp-session-id") {
                    Some(v.trim().to_string())
                } else {
                    None
                }
            });
            let json = serde_json::from_str(body_str).expect("json body");
            (status, mcp_session, json)
        }

        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0.1.0" }
            }
        })
        .to_string();
        let (init_status, mcp_sid, init_json) = post_mcp(addr, None, &init_body).await;
        assert_eq!(init_status, 200);
        assert_eq!(init_json["result"]["serverInfo"]["name"], "axp-cu");
        let mcp_sid = mcp_sid.expect("Mcp-Session-Id header");

        let tools_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        })
        .to_string();
        let (tools_status, _, tools_json) = post_mcp(addr, Some(&mcp_sid), &tools_body).await;
        assert_eq!(tools_status, 200);
        let tools = tools_json["result"]["tools"]
            .as_array()
            .expect("tools array");
        assert!(
            tools.iter().any(|t| t["name"] == "ui_click"),
            "expected ui_click in tools: {tools_json}"
        );

        let res_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/list",
            "params": {}
        })
        .to_string();
        let (res_status, _, res_json) = post_mcp(addr, Some(&mcp_sid), &res_body).await;
        assert_eq!(res_status, 200);
        let resources = res_json["result"]["resources"]
            .as_array()
            .expect("resources array");
        assert!(
            resources.iter().any(|r| r["uri"] == "desktop://a11y"),
            "expected desktop://a11y in resources: {res_json}"
        );
        assert!(
            resources.iter().any(|r| r["uri"] == "desktop://monitors"),
            "expected desktop://monitors in resources: {res_json}"
        );

        server.abort();
    }

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "{prefix}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("time")
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn durable_state_persists_session_across_restart() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp_guard = TempDirGuard::new("axp-cu-durable-test");
        let tmp_dir = &tmp_guard.0;
        let tmp_str = tmp_dir.to_string_lossy().to_string();

        let args = Args::try_parse_from([
            "axp-cu-server",
            "--min-protocol-version",
            "1.0.0",
            "--state-dir",
            &tmp_str,
            "--host-id",
            "test-host",
        ])
        .expect("parse args");

        let policy1 = build_server_policy(&args, "test", &[], None).expect("policy 1");
        let runtime1 = AxpRuntime::with_registry(ProviderRegistry::new());
        let app_state1 = AppState::with_runtime(runtime1)
            .try_with_policy(policy1)
            .expect("app state 1");
        let router1 = axp_transport::build_router(app_state1.clone());
        let listener1 = TcpListener::bind("127.0.0.1:0").await.expect("bind 1");
        let addr1 = listener1.local_addr().expect("addr 1");
        let server1 = tokio::spawn(async move {
            let _ = axum::serve(listener1, router1).await;
        });

        let open_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none",
                "capabilities": []
            }
        })
        .to_string();
        let mut stream = tokio::net::TcpStream::connect(addr1)
            .await
            .expect("connect");
        let req = format!(
            "POST / HTTP/1.1\r\nHost: {addr1}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{open_body}",
            open_body.len()
        );
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        let raw = String::from_utf8(buf).expect("utf8");
        let (_, body_str) = raw.split_once("\r\n\r\n").expect("sep");
        let open_json: serde_json::Value = serde_json::from_str(body_str).expect("json");
        let session_id = open_json["result"]["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();
        let cap_token = open_json["result"]["cap_token"]
            .as_str()
            .expect("cap_token")
            .to_string();

        server1.abort();
        let _ = server1.await;
        app_state1.runtime.shutdown();
        drop(app_state1);

        let policy2 = build_server_policy(&args, "test", &[], None).expect("policy 2");
        let runtime2 = AxpRuntime::with_registry(ProviderRegistry::new());
        let app_state2 = AppState::with_runtime(runtime2)
            .try_with_policy(policy2)
            .expect("app state 2");
        let restored = app_state2.restored_state().expect("restored state");
        assert!(
            restored.session_ids.iter().any(|id| id.0 == session_id),
            "expected restored session_id {session_id}"
        );
        assert!(
            app_state2
                .sessions
                .authorize_and_read(
                    &axp_proto::SessionId(session_id),
                    &cap_token,
                    |guard| !guard.is_closing() && !guard.is_expired(),
                )
                .unwrap_or(false),
            "restored session should remain authorized"
        );
    }

    #[test]
    fn non_loopback_listen_fails_closed_without_bootstrap_token() {
        let args = Args::try_parse_from(["axp-cu-server", "--listen", "0.0.0.0:7878"])
            .expect("parse args");
        let err = build_server_policy(&args, "test", &[], None)
            .expect_err("non-loopback without token must fail");
        assert!(err.to_string().contains("bootstrap-token"));

        let ok = build_server_policy(&args, "test", &[], Some("secret"));
        assert!(ok.is_ok(), "non-loopback with token should succeed");
    }

    #[test]
    fn local_discovery_publishes_and_cleans_up_on_drop() {
        let tmp_guard = TempDirGuard::new("axp-cu-discovery-test");
        let tmp_dir = &tmp_guard.0;

        let addr: SocketAddr = "127.0.0.1:17878".parse().expect("addr");
        let guard = axp_transport::LocalEndpointGuard::publish_in(
            tmp_dir,
            "axp-cu",
            format!("http://{addr}"),
            None,
            Some("AXP Computer-Use Server".to_string()),
            "1.0.0",
        )
        .expect("publish_in");

        let service_dir = tmp_dir.join("axp-cu");
        let pid_file = service_dir.join(format!("{}.json", std::process::id()));
        let latest_file = service_dir.join("latest.json");
        assert!(pid_file.exists(), "pid manifest should exist");
        assert!(latest_file.exists(), "latest.json should exist");

        let manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pid_file).expect("read pid"))
                .expect("json");
        assert_eq!(manifest["supported_versions"], serde_json::json!(["1.0.0"]));

        drop(guard);
        assert!(!pid_file.exists(), "pid manifest should be removed on drop");
    }

    #[test]
    fn policy_rejects_empty_bootstrap_token_state_dir_parent_dir_and_host_id() {
        let empty_tok = Args::try_parse_from(["axp-cu-server", "--bootstrap-token", ""])
            .expect("parse empty token");
        assert!(resolve_bootstrap_token(&empty_tok).is_err());

        assert!(Args::try_parse_from(["axp-cu-server", "--state-dir", ""]).is_err());
        let mut empty_state = Args::try_parse_from(["axp-cu-server"]).expect("parse defaults");
        empty_state.state_dir = Some(std::path::PathBuf::new());
        assert!(build_server_policy(&empty_state, "test", &[], None).is_err());

        let parent_state = Args::try_parse_from(["axp-cu-server", "--state-dir", "../escape"])
            .expect("parse parent state-dir");
        assert!(build_server_policy(&parent_state, "test", &[], None).is_err());

        let empty_host = Args::try_parse_from(["axp-cu-server", "--host-id", "   "])
            .expect("parse blank host-id");
        assert!(build_server_policy(&empty_host, "test", &[], None).is_err());
    }

    #[tokio::test]
    async fn media_routes_require_session_when_bootstrap_token_is_set() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let app_state = AppState::with_runtime(AxpRuntime::new())
            .try_with_policy(ServerPolicy::default().with_allow_dev_none(true))
            .expect("policy");
        let cap_token = axp_core::CapToken::generate().expect("token");
        app_state
            .sessions
            .open(
                axp_proto::SessionId("sess-1".to_string()),
                None,
                axp_proto::EnforcementTier::DevNone,
                axp_core::CapabilitySet::default(),
                cap_token.clone(),
            )
            .expect("open session");

        const PATHS: [&str; 5] = [
            "/media/screen.jpg",
            "/media/crop?x=0&y=0&w=8&h=8",
            "/media/delta",
            "/media/history",
            "/media/stream",
        ];

        async fn serve(app_state: &AppState, require_session: bool) -> SocketAddr {
            // Stub handlers keep the test independent of a real display.
            let media_routes = PATHS.iter().fold(axum::Router::new(), |router, path| {
                let route = path.split('?').next().expect("route");
                router.route(route, axum::routing::get(|| async { "frame" }))
            });
            let router = guard_media_routes(media_routes, app_state, require_session);
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            tokio::spawn(async move {
                let _ = axum::serve(listener, router).await;
            });
            addr
        }

        async fn status(addr: SocketAddr, path: &str, auth: &str) -> String {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let req =
                format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            String::from_utf8_lossy(&buf)
                .split(' ')
                .nth(1)
                .unwrap_or_default()
                .to_string()
        }

        let good = format!(
            "Authorization: Bearer {}\r\nX-Axp-Session-Id: sess-1\r\n",
            cap_token.expose()
        );
        let wrong = "Authorization: Bearer wrong\r\nX-Axp-Session-Id: sess-1\r\n";

        let guarded = serve(&app_state, true).await;
        for path in PATHS {
            assert_eq!(
                status(guarded, path, "").await,
                "401",
                "{path} without auth"
            );
            assert_eq!(
                status(guarded, path, wrong).await,
                "401",
                "{path} wrong token"
            );
            assert_eq!(
                status(guarded, path, &good).await,
                "200",
                "{path} live session"
            );
        }
        assert_eq!(
            status(guarded, "/media/screen.jpg?cap_token=leak", &good).await,
            "401"
        );

        let open = serve(&app_state, false).await;
        assert_eq!(status(open, "/media/screen.jpg", "").await, "200");
    }

    #[tokio::test]
    async fn custom_routes_enforce_host_guard_middleware() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let backend = Arc::new(
            CuBackend::resolve(BackendArg::Auto, None, std::env::consts::OS).expect("backend"),
        );
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let allowed_hosts = Arc::new(vec!["studio.internal".to_string()]);
        let router =
            media::media_router_with_allowed_origins(media_cache, Arc::new(Vec::new())).layer(
                axum::middleware::from_fn_with_state(allowed_hosts, ws::host_guard_middleware),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        async fn get_status(addr: SocketAddr, host: &str) -> String {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let req = format!(
                "GET /media/screen.jpg HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = vec![0u8; 256];
            let n = stream.read(&mut buf).await.expect("read");
            String::from_utf8_lossy(&buf[..n]).to_string()
        }

        let evil = get_status(addr, "evil.example:7878").await;
        assert!(
            evil.starts_with("HTTP/1.1 403"),
            "expected 403, got: {evil}"
        );

        let allowed = get_status(addr, "studio.internal:7878").await;
        assert!(
            !allowed.starts_with("HTTP/1.1 403") && !allowed.starts_with("HTTP/1.1 400"),
            "expected allowed Host to pass middleware, got: {allowed}"
        );

        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn vendor_profile_desktop_negotiates_only_when_requested() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let args = Args::try_parse_from(["axp-cu-server", "--min-protocol-version", "1.0.0"])
            .expect("parse args");
        let policy = build_server_policy(&args, "test", &[], None).expect("policy");
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("app state");
        let router = axp_transport::build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        async fn post_rpc(addr: SocketAddr, body: &str) -> serde_json::Value {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let req = format!(
                "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let raw = String::from_utf8(buf).expect("utf8");
            let (_, body_str) = raw.split_once("\r\n\r\n").expect("sep");
            serde_json::from_str(body_str).expect("json")
        }

        let with_profile = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none",
                "capabilities": [],
                "profiles": {
                    "x-axp-cu.desktop": ["0.1"]
                }
            }
        })
        .to_string();
        let resp_with = post_rpc(addr, &with_profile).await;
        assert_eq!(
            resp_with["result"]["profiles"]["x-axp-cu.desktop"]["version"], "0.1",
            "expected negotiated vendor profile: {resp_with}"
        );

        let without_profile = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none",
                "capabilities": []
            }
        })
        .to_string();
        let resp_without = post_rpc(addr, &without_profile).await;
        assert!(
            resp_without["result"]["profiles"]
                .get("x-axp-cu.desktop")
                .is_none(),
            "vendor profile should not be negotiated when omitted: {resp_without}"
        );

        server.abort();
    }

    #[test]
    fn cli_parses_max_sessions_and_validates_allowed_hosts() {
        let zero = Args::try_parse_from(["axp-cu-server", "--max-sessions", "0"])
            .expect("parse max-sessions 0");
        assert!(build_server_policy(&zero, "test", &[], None).is_err());

        for bad_host in ["example.com:8080", "[::1]:8080", "127.0.0.1.", ""] {
            let bad = Args::try_parse_from(["axp-cu-server", "--allowed-host", bad_host])
                .expect("parse bad allowed-host");
            assert!(
                build_server_policy(&bad, "test", &[], None).is_err(),
                "expected --allowed-host {bad_host:?} to be rejected"
            );
        }

        let valid = Args::try_parse_from([
            "axp-cu-server",
            "--max-sessions",
            "8",
            "--allowed-host",
            "STUDIO.INTERNAL.",
            "--allowed-host",
            "2001:0db8::1",
        ])
        .expect("parse valid flags");
        let policy = build_server_policy(&valid, "test", &[], None).expect("build policy");
        assert_eq!(policy.max_sessions, Some(8));
        assert_eq!(policy.max_mcp_sessions, 8);
        assert!(!policy.allow_workspace_resources);
        assert_eq!(policy.mcp_server_name.as_deref(), Some("axp-cu"));
        assert_eq!(
            policy.allowed_hosts,
            vec!["studio.internal".to_owned(), "[2001:db8::1]".to_owned()]
        );
    }

    #[tokio::test]
    async fn beta5_discovery_workspace_rejection_and_max_sessions_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let args = Args::try_parse_from([
            "axp-cu-server",
            "--min-protocol-version",
            "1.0.0",
            "--max-sessions",
            "1",
        ])
        .expect("parse args");
        let policy = build_server_policy(&args, "test", &[], None).expect("policy");
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("app state");
        let router = axp_transport::build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        async fn http_json(
            addr: SocketAddr,
            method: &str,
            path: &str,
            body: Option<&str>,
        ) -> serde_json::Value {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let payload = body.unwrap_or("");
            let req = if body.is_some() {
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            } else {
                format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
            };
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let raw = String::from_utf8(buf).expect("utf8");
            let (_, body_str) = raw.split_once("\r\n\r\n").expect("http separator");
            serde_json::from_str(body_str).expect("json body")
        }

        // 1. L0 discovery omits artifact and terminal-channel endpoints and serves custom quickstart.
        let disc = http_json(addr, "GET", "/", None).await;
        assert!(
            disc["endpoints"].get("artifacts").is_none(),
            "artifacts endpoint must be omitted when axp.artifact is disabled: {disc}"
        );
        assert!(
            disc["endpoints"].get("artifact").is_none(),
            "artifact endpoint must be omitted when axp.artifact is disabled: {disc}"
        );
        assert!(
            disc["endpoints"].get("channel_attach").is_none(),
            "channel_attach endpoint must be omitted when axp.channel is disabled: {disc}"
        );
        let quickstart = disc["quickstart"].as_array().expect("quickstart array");
        assert!(
            quickstart
                .iter()
                .any(|s| s.as_str().is_some_and(|t| t.contains("x-axp-cu.desktop"))),
            "expected x-axp-cu.desktop in quickstart: {disc}"
        );
        assert!(
            quickstart
                .iter()
                .any(|s| s.as_str().is_some_and(|t| t.contains("desktop://scene"))),
            "expected desktop://scene in quickstart: {disc}"
        );

        // 2. Workspace resources are rejected on session.open (allow_workspace_resources = false).
        let ws_open = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none",
                "resources": [{ "kind": "workspace", "path": "/tmp" }],
                "capabilities": []
            }
        })
        .to_string();
        let ws_resp = http_json(addr, "POST", "/", Some(&ws_open)).await;
        assert!(
            ws_resp.get("error").is_some(),
            "workspace resource must be rejected: {ws_resp}"
        );

        // 3. First valid session succeeds; second hits max_sessions = 1.
        let valid_open = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session.open",
            "params": {
                "protocol_version": "1.0.0",
                "sandbox_tier": "dev-none",
                "capabilities": []
            }
        })
        .to_string();
        let first = http_json(addr, "POST", "/", Some(&valid_open)).await;
        assert!(
            first["result"]["session_id"].is_string(),
            "first session should succeed: {first}"
        );

        let second = http_json(addr, "POST", "/", Some(&valid_open)).await;
        assert!(
            second.get("error").is_some(),
            "second session must fail at max_sessions=1: {second}"
        );
        assert_eq!(
            second["error"]["data"]["details"]["reason"], "resource_limit",
            "expected resource_limit error reason: {second}"
        );
        assert_eq!(
            second["error"]["data"]["details"]["limit"], "max_sessions",
            "expected max_sessions limit detail: {second}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn quickstart_session_open_executes_job_and_state_read_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let backend = Arc::new(
            CuBackend::resolve(BackendArg::Auto, None, std::env::consts::OS).expect("backend"),
        );
        let plugins = axp_cu_core::PluginRegistry::new();
        let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let cu_provider = Arc::new(
            build_cu_provider_with_options(
                Arc::clone(&backend),
                &plugins,
                None,
                Some(Arc::clone(&a11y_cache)),
                true,
            )
            .expect("provider"),
        );
        let default_caps = default_cu_capabilities(&cu_provider).expect("default caps");
        runtime.register_provider(cu_provider).expect("register");
        let a11y_provider = Arc::new(
            DesktopA11yProvider::new(Arc::clone(&a11y_cache))
                .with_monitors(Arc::clone(&backend) as Arc<dyn ScreenCapture>),
        );
        runtime.state().register_provider("desktop", a11y_provider);

        let args = Args::try_parse_from(["axp-cu-server", "--min-protocol-version", "1.0.0"])
            .expect("parse args");
        let policy = build_server_policy(&args, "test", &default_caps, None).expect("policy");
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("app state");
        let router = axp_transport::build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        async fn http_json(
            addr: SocketAddr,
            method: &str,
            path: &str,
            extra_headers: &str,
            body: Option<&str>,
        ) -> serde_json::Value {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let payload = body.unwrap_or("");
            let req = if body.is_some() {
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            } else {
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{extra_headers}Connection: close\r\n\r\n"
                )
            };
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let raw = String::from_utf8(buf).expect("utf8");
            let (_, body_str) = raw.split_once("\r\n\r\n").expect("http separator");
            serde_json::from_str(body_str).expect("json body")
        }

        // 1. Fetch L0 discovery and extract the literal JSON-RPC payload from quickstart[0].
        let disc = http_json(addr, "GET", "/", "", None).await;
        let step0 = disc["quickstart"][0].as_str().expect("quickstart[0]");
        let open_body = step0
            .strip_prefix("POST / ")
            .and_then(|rest| rest.split_once(" (").map(|(json, _)| json))
            .expect("quickstart[0] JSON payload");

        // 2. Execute the literal quickstart session.open payload.
        let opened = http_json(addr, "POST", "/", "", Some(open_body)).await;
        let session_id = opened["result"]["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();
        let cap_token = opened["result"]["cap_token"]
            .as_str()
            .expect("cap_token")
            .to_string();
        let profiles = &opened["result"]["profiles"];
        assert!(
            profiles.get("axp.execution").is_some(),
            "quickstart session must negotiate axp.execution: {opened}"
        );
        assert!(
            profiles.get("axp.state").is_some(),
            "quickstart session must negotiate axp.state: {opened}"
        );
        assert_eq!(
            profiles["x-axp-cu.desktop"]["version"], "0.1",
            "quickstart session must negotiate x-axp-cu.desktop: {opened}"
        );

        let auth_hdrs =
            format!("Authorization: Bearer {cap_token}\r\nx-axp-session-id: {session_id}\r\n");

        // 3. Verify job.start works on the quickstart-opened session (axp.execution).
        let job_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "job.start",
            "params": {
                "kind": "capability",
                "name": "ui_click",
                "params": { "x": 10, "y": 20 },
                "wait_ms": 5000
            }
        })
        .to_string();
        let job_resp = http_json(addr, "POST", "/", &auth_hdrs, Some(&job_body)).await;
        assert!(
            job_resp.get("error").is_none(),
            "job.start must succeed on quickstart session: {job_resp}"
        );

        // 4. Verify state.read works on the quickstart-opened session (axp.state).
        let state_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "state.read",
            "params": { "uri": "desktop://monitors" }
        })
        .to_string();
        let state_resp = http_json(addr, "POST", "/", &auth_hdrs, Some(&state_body)).await;
        assert!(
            state_resp.get("error").is_none(),
            "state.read must succeed on quickstart session: {state_resp}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn mcp_screen_capture_emits_native_image_content_block() {
        use axp_cu_core::{
            A11ySnapshot, BoxFuture, ClickButton, CuError, CuResult, ExecResult, Screenshot,
            ShellExecutor,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        struct StubPngBackend;

        impl ScreenCapture for StubPngBackend {
            fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
                Box::pin(async {
                    let img = image::RgbImage::from_pixel(4, 4, image::Rgb([10, 20, 30]));
                    let mut png = Vec::new();
                    image::DynamicImage::ImageRgb8(img)
                        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                        .expect("encode 4x4 png");
                    Ok(Screenshot {
                        bytes: png,
                        mime_type: "image/png".to_owned(),
                        width: Some(4),
                        height: Some(4),
                    })
                })
            }
        }

        impl InputInjector for StubPngBackend {
            fn click(
                &self,
                _x: i32,
                _y: i32,
                _button: ClickButton,
                _double: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { Err(CuError::Unsupported("stub".into())) })
            }
            fn type_text(
                &self,
                _text: &str,
                _press_enter: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { Err(CuError::Unsupported("stub".into())) })
            }
            fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { Err(CuError::Unsupported("stub".into())) })
            }
            fn scroll(
                &self,
                _x: i32,
                _y: i32,
                _clicks: i32,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { Err(CuError::Unsupported("stub".into())) })
            }
        }

        impl ShellExecutor for StubPngBackend {
            fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { Err(CuError::Unsupported("stub".into())) })
            }
        }

        impl A11yReader for StubPngBackend {
            fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
                Box::pin(async {
                    Ok(A11ySnapshot {
                        nodes: Vec::new(),
                        truncated: false,
                    })
                })
            }
        }

        let backend = Arc::new(StubPngBackend);
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let plugins = axp_cu_core::PluginRegistry::new();
        let runtime = AxpRuntime::with_registry(ProviderRegistry::new());
        let cu_provider = Arc::new(
            build_cu_provider_with_options(
                Arc::clone(&backend),
                &plugins,
                Some(media_cache),
                None,
                false,
            )
            .expect("provider"),
        );
        let default_caps = default_cu_capabilities(&cu_provider).expect("default caps");
        runtime.register_provider(cu_provider).expect("register");

        let args =
            Args::try_parse_from(["axp-cu-server", "--min-protocol-version", "1.0.0", "--mcp"])
                .expect("parse args");
        let policy = build_server_policy(&args, "stub", &default_caps, None).expect("policy");
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(policy)
            .expect("app state");
        let router = axp_transport::build_router(app_state);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        async fn post_mcp(
            addr: SocketAddr,
            session_id: Option<&str>,
            body: &str,
        ) -> (u16, Option<String>, serde_json::Value) {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let session_hdr = session_id
                .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST /mcp HTTP/1.1\r\n\
                 Host: 127.0.0.1:{}\r\n\
                 Content-Type: application/json\r\n\
                 Accept: application/json\r\n\
                 MCP-Protocol-Version: 2025-06-18\r\n\
                 {session_hdr}\
                 Content-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                addr.port(),
                body.len()
            );
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let raw = String::from_utf8(buf).expect("utf8");
            let (head, body_str) = raw.split_once("\r\n\r\n").expect("http separator");
            let status = head
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .expect("status");
            let mcp_session = head.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("mcp-session-id") {
                    Some(v.trim().to_string())
                } else {
                    None
                }
            });
            let json = serde_json::from_str(body_str).expect("json body");
            (status, mcp_session, json)
        }

        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0.1.0" }
            }
        })
        .to_string();
        let (st, mcp_sid, _) = post_mcp(addr, None, &init_body).await;
        assert_eq!(st, 200);
        let mcp_sid = mcp_sid.expect("Mcp-Session-Id");

        let call_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "screen_capture", "arguments": {} }
        })
        .to_string();
        let (call_st, _, call_json) = post_mcp(addr, Some(&mcp_sid), &call_body).await;
        assert_eq!(call_st, 200);

        let content = call_json["result"]["content"]
            .as_array()
            .expect("content array");
        let img = content
            .iter()
            .find(|block| block["type"] == "image")
            .expect("expected native MCP image content block");
        assert_eq!(img["mimeType"], "image/png");
        assert!(
            img["data"].as_str().is_some_and(|s| !s.is_empty()),
            "expected non-empty PNG base64: {img}"
        );
        assert!(
            call_json["result"]["structuredContent"]
                .get("image_base64")
                .is_none(),
            "image_base64 must be stripped from structuredContent: {call_json}"
        );

        // screen_observe(include_image: true) emits native JPEG image block.
        let obs_on = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "screen_observe", "arguments": { "include_image": true } }
        })
        .to_string();
        let (st, _, obs_on_json) = post_mcp(addr, Some(&mcp_sid), &obs_on).await;
        assert_eq!(st, 200);
        let obs_img = obs_on_json["result"]["content"]
            .as_array()
            .expect("content")
            .iter()
            .find(|block| block["type"] == "image")
            .expect("expected native JPEG image block for screen_observe");
        assert_eq!(obs_img["mimeType"], "image/jpeg");
        assert!(
            obs_on_json["result"]["structuredContent"]
                .get("image_base64")
                .is_none(),
            "image_base64 must be stripped from screen_observe structuredContent"
        );

        // screen_observe(include_image: false) emits no image block and no image_omitted flag.
        let obs_off = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "screen_observe", "arguments": { "include_image": false } }
        })
        .to_string();
        let (st, _, obs_off_json) = post_mcp(addr, Some(&mcp_sid), &obs_off).await;
        assert_eq!(st, 200);
        assert!(
            !obs_off_json["result"]["content"]
                .as_array()
                .expect("content")
                .iter()
                .any(|block| block["type"] == "image"),
            "include_image=false must not emit image block: {obs_off_json}"
        );
        assert!(
            obs_off_json["result"]["structuredContent"]
                .get("image_omitted")
                .is_none(),
            "include_image=false must not set image_omitted: {obs_off_json}"
        );

        // screen_crop emits native PNG image block.
        let crop_call = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "screen_crop",
                "arguments": { "x": 0, "y": 0, "w": 4, "h": 4, "coord_space": "image" }
            }
        })
        .to_string();
        let (st, _, crop_json) = post_mcp(addr, Some(&mcp_sid), &crop_call).await;
        assert_eq!(st, 200);
        let crop_img = crop_json["result"]["content"]
            .as_array()
            .expect("content")
            .iter()
            .find(|block| block["type"] == "image")
            .expect("expected native PNG image block for screen_crop");
        assert_eq!(crop_img["mimeType"], "image/png");
        assert!(
            crop_json["result"]["structuredContent"]
                .get("image_base64")
                .is_none(),
            "image_base64 must be stripped from screen_crop structuredContent"
        );

        server.abort();
    }
}
