//! `nurvoice-connect [--config <file>] [--check]`
//!
//! Without `--config` the file named by `NURVOICE_CONNECT_CONFIG` is read,
//! and without that the built-in defaults apply (push in disabled mode on
//! 127.0.0.1:8080). `--check` validates the configuration and exits.

use std::path::PathBuf;
use std::sync::Arc;

use nurvoice_connect::config::Config;
use nurvoice_connect::{AppState, install_crypto, serve};
use tracing_subscriber::EnvFilter;

// Same list as nurvoice_base::logging::DEFAULT_FILTER (this crate is deployed without the base crate).
const DEFAULT_FILTER: &str = "info,iroh=warn,iroh_base=warn,iroh_relay=warn,iroh_dns=warn,iroh_metrics=warn,\
noq=warn,noq_proto=warn,noq_udp=warn,n0_future=warn,n0_watcher=warn,n0_dns_resolver=warn,\
quinn=warn,quinn_proto=warn,quinn_udp=warn,rustls=warn,hyper=warn,hyper_util=warn,hyper_rustls=warn,\
h2=warn,reqwest=warn,mdns_sd=warn,netwatch=warn,portmapper=warn,tracing=off";

fn usage() -> ! {
    eprintln!("usage: nurvoice-connect [--config <file>] [--check]");
    std::process::exit(2);
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER)),
        )
        .with_target(false)
        // plain text in container logs and journald
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();

    let mut config_path = std::env::var_os("NURVOICE_CONNECT_CONFIG").map(PathBuf::from);
    let mut check = false;
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--config" | "-c") => {
                config_path = Some(args.next().unwrap_or_else(|| usage()).into())
            }
            Some("--check") => check = true,
            Some("--version" | "-V") => {
                println!("nurvoice-connect {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => usage(),
        }
    }
    let cfg = match &config_path {
        Some(p) => Config::load(p)?,
        None => Config::default(),
    };
    if check {
        println!("configuration ok");
        return Ok(());
    }
    install_crypto();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run(cfg))
}

async fn run(cfg: Config) -> anyhow::Result<()> {
    let state = Arc::new(AppState::from_config(&cfg)?);

    #[cfg(feature = "relay")]
    let relay = if cfg.relay.enabled {
        Some(nurvoice_connect::relay::spawn(&cfg.relay).await?)
    } else {
        None
    };
    #[cfg(not(feature = "relay"))]
    anyhow::ensure!(
        !cfg.relay.enabled,
        "relay.enabled, but this build has no relay feature"
    );

    let listener = tokio::net::TcpListener::bind(cfg.listen).await?;
    tracing::info!(
        addr = %listener.local_addr()?,
        push = state.push.is_some(),
        bridge = cfg.bridge.enabled,
        relay = cfg.relay.enabled,
        "nurvoice-connect listening"
    );
    serve(listener, state, shutdown_signal()).await?;

    #[cfg(feature = "relay")]
    if let Some(r) = relay {
        r.shutdown()
            .await
            .map_err(|e| anyhow::anyhow!("relay: {e}"))?;
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(s) => s,
                Err(_) => {
                    let _ = ctrl_c.await;
                    return;
                }
            };
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
    tracing::info!("shutting down");
}
