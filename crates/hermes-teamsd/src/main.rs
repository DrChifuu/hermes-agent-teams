mod auth;
mod roles;
mod routes;
mod state;

use crate::auth::AuthMode;
use crate::routes::build_router;
use crate::state::AppState;
use axum::http::Method;
use hermes_teams_core::TeamsConfig;
use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio::net::TcpListener;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tracing::info;
use tracing_subscriber::EnvFilter;

/// Print-only flags. These must never run startup recovery nor reserve state.
fn handle_cli_args() {
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "hermes-teamsd {}\n\nUsage: hermes-teamsd [--help|--version|--probe]\n\nEnv:\n  HERMES_TEAMS_HOST (default 127.0.0.1)\n  HERMES_TEAMS_PORT (default 17890)\n  HERMES_TEAMS_AUTH_MODE (legacy|token-v1)\n  HERMES_TEAMS_CONFIG\n  HERMES_TEAMS_DEFAULT_WORKSPACE\n  HERMES_TEAMS_ALLOWED_ORIGINS (comma-separated extra CORS origins)\n\nProbe a running sidecar with GET /health, never with --help/--version.",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("hermes-teamsd {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--probe" => {
                // Side-effect free: no config load, no recovery, no listener.
                println!(
                    "{{\"ok\":true,\"service\":\"hermes-teamsd\",\"version\":\"{}\",\"probe\":true}}",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            _ => {}
        }
    }
}

fn allowlisted_origins() -> Vec<String> {
    env::var("HERMES_TEAMS_ALLOWED_ORIGINS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// CORS: same-origin loopback UI plus an explicit allowlist — never `*`.
fn cors_layer(extra: Vec<String>) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, _parts| {
            let Ok(value) = origin.to_str() else {
                return false;
            };
            if extra.iter().any(|allowed| allowed == value) {
                return true;
            }
            let Some(rest) = value.strip_prefix("http://") else {
                return false;
            };
            let authority = rest.split('/').next().unwrap_or("");
            let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
            matches!(host, "127.0.0.1" | "localhost" | "[::1]" | "::1")
        }))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            axum::http::header::CONTENT_TYPE,
            axum::http::header::IF_NONE_MATCH,
            axum::http::HeaderName::from_static("x-hermes-sidecar-token"),
        ])
}

#[tokio::main]
async fn main() {
    handle_cli_args();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let host = env::var("HERMES_TEAMS_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port: u16 = env::var("HERMES_TEAMS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(17890);
    let addr: SocketAddr = format!("{host}:{port}")
        .parse()
        .expect("valid HERMES_TEAMS_HOST:HERMES_TEAMS_PORT");

    // Reserve the listener BEFORE startup recovery: two daemons must never race the same
    // port while one of them is still mutating state (CONTRATO §7).
    let listener = TcpListener::bind(addr)
        .await
        .expect("bind loopback listener");

    let default_workspace = env::var("HERMES_TEAMS_DEFAULT_WORKSPACE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map_or_else(
            || env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            PathBuf::from,
        );

    let config = match env::var("HERMES_TEAMS_CONFIG") {
        Ok(path) if !path.trim().is_empty() => match TeamsConfig::load_yaml(&path) {
            Ok(cfg) => cfg,
            Err(err) => {
                eprintln!("Failed to load HERMES_TEAMS_CONFIG ({path}): {err}");
                std::process::exit(1);
            }
        },
        _ => {
            let default_cfg_path = env::var("HERMES_HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    env::var("HOME")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(|h| PathBuf::from(h).join(".hermes"))
                })
                .map(|h| h.join("agent-teams.yaml"));
            match default_cfg_path {
                Some(ref p) if p.is_file() => match TeamsConfig::load_yaml(p) {
                    Ok(cfg) => {
                        info!(path = %p.display(), "loaded owner agent-teams.yaml");
                        cfg
                    }
                    Err(err) => {
                        eprintln!("Failed to load {} ({err})", p.display());
                        std::process::exit(1);
                    }
                },
                _ => TeamsConfig::default(),
            }
        }
    };

    let auth_mode = AuthMode::from_env();
    let app_state = AppState::new(auth_mode, default_workspace.clone(), config);
    // CONTRATO §7: one writer per store. The port is not enough — a second daemon on another
    // port must not write the same `.agent-teams` (t18/B2). `flock` dies with the process.
    // Ownership is registered in the AppState cache so every later mutation of this store
    // (recovery included) reuses the same `flock` instead of re-locking it (t21/B2).
    match app_state.claim_store(&default_workspace) {
        Ok(lock) => {
            info!(root = %lock.path().display(), "acquired exclusive state-store lock");
        }
        Err(err) => {
            eprintln!(
                "hermes-teamsd: refusing to start: {err}. Another instance owns {}.",
                default_workspace.join(app_state.state_dir_name()).display()
            );
            std::process::exit(2);
        }
    }
    // Recovery happens only after the port is ours, so a second instance fails at bind().
    // At startup no bridge has reported its live handles yet: recover only SID-less
    // executions, never a task that may still own a running child (t24/B2).
    let recovered = app_state.recover_workspaces_with(
        None,
        &std::collections::HashSet::new(),
        None,
        None,
        crate::state::RecoveryInventory::Unknown,
    );
    match recovered {
        Ok(n) if n > 0 => info!(
            recovered = n,
            "recovered stranded team tasks on daemon startup"
        ),
        Err(err) => tracing::error!(%err, "startup recovery incomplete; bridge must retry"),
        _ => {}
    }

    let app = build_router(app_state).layer(cors_layer(allowlisted_origins()));

    info!(
        %addr,
        ?auth_mode,
        default_workspace = %default_workspace.display(),
        "starting hermes-teamsd sidecar"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("serve hermes-teamsd");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    info!("hermes-teamsd shutting down gracefully");
}
