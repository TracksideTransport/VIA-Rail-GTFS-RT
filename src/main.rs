//! The service binary: logging, configuration from the environment, and the orchestrator until
//! SIGTERM or SIGINT.
//!
//! Exit codes: 0 after a clean shutdown, 1 on a fatal runtime error (such as failing to bind),
//! 2 on invalid configuration. The reason goes to stderr.

#![forbid(unsafe_code)]

use std::io::IsTerminal as _;
use std::process::ExitCode;

use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use via_rail_gtfs_rt::config::Config;
use via_rail_gtfs_rt::orchestrator::run;

/// Plain-text logs on stderr at `info`, or as `RUST_LOG` says; colour only on a terminal.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .try_init();
}

/// Resolves on SIGINT (Ctrl-C) or, on Unix, SIGTERM.
async fn shutdown_signal() {
    let interrupt = async {
        if tokio::signal::ctrl_c().await.is_err() {
            warn!("cannot listen for SIGINT");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => {
                warn!("cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => info!("SIGINT received"),
        () = terminate => info!("SIGTERM received"),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let cfg = match Config::from_process_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("via-rail-gtfs-rt: {e}");
            return ExitCode::from(2);
        }
    };
    match run(cfg, shutdown_signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("via-rail-gtfs-rt: {e}");
            ExitCode::from(1)
        }
    }
}
