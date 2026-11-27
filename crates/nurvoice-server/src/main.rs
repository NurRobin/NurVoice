//! `nurvoice-server [--config <file>] [--roles worker,router,cache,collection] [--check] [--ticket <client>]`
//!
//! Without `--config` the file named by `NURVOICE_SERVER_CONFIG` is read,
//! else `/etc/nurvoice-server/server.toml`. `--roles` overrides the roles
//! of the file. `--check` validates the configuration; `--ticket` prints
//! the pairing link for a client of `[[tokens]]`.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use nurvoice_net::p2p::{P2p, P2pConfig};
use nurvoice_net::relay::RelayPolicy;
use nurvoice_proto::pairing::IrohAddr;
use nurvoice_server::app;
use nurvoice_server::config::{Config, Relays, Role};

const USAGE: &str = "usage: nurvoice-server [--config <file>] [--roles worker,router,cache,collection] [--check] [--ticket <client>]";

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(nurvoice_base::logging::DEFAULT_FILTER)).init();
    let mut config_path = std::env::var_os("NURVOICE_SERVER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/nurvoice-server/server.toml"));
    let (mut roles, mut check, mut ticket) = (None, false, None);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config" | "-c" => config_path = args.next().context(USAGE)?.into(),
            "--roles" => {
                let list = args.next().context(USAGE)?;
                let parsed: Option<Vec<Role>> = list
                    .split(',')
                    .filter(|s| !s.trim().is_empty())
                    .map(Role::parse)
                    .collect();
                roles = Some(parsed.with_context(|| {
                    format!("--roles {list}: worker, router, cache, collection")
                })?);
            }
            "--check" => check = true,
            "--ticket" => ticket = Some(args.next().context(USAGE)?),
            "--version" | "-V" => {
                println!("nurvoice-server {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => bail!("unexpected argument {a:?}\n{USAGE}"),
        }
    }
    let mut cfg = Config::load(&config_path)?;
    if let Some(r) = roles {
        cfg.roles = r;
        cfg.check()?;
    }
    if check {
        println!("configuration ok: roles {:?}", cfg.roles);
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        // one transcription at a time, the rest is I/O: two threads are plenty
        .worker_threads(2)
        .max_blocking_threads(8)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .enable_all()
        .build()?;
    rt.block_on(async move {
        match ticket {
            Some(client) => print_ticket(&cfg, &client).await,
            None => run(cfg).await,
        }
    })
}

fn relay_policy(cfg: &Config) -> Result<RelayPolicy> {
    Ok(match &cfg.listen.relays {
        Relays::Default => RelayPolicy::default(),
        Relays::Word(w) if w == "none" => RelayPolicy::disabled(),
        Relays::Word(_) => RelayPolicy::default(),
        Relays::List(urls) => {
            let urls = RelayPolicy::parse_urls(urls.iter().map(String::as_str))
                .map_err(anyhow::Error::msg)?;
            if cfg.listen.relay_fallback {
                RelayPolicy::with_primary(urls)
            } else {
                RelayPolicy::only(urls)
            }
        }
    })
}

/// The iroh endpoint, when the server listens on iroh or reaches a node by it.
async fn bind_p2p(cfg: &Config) -> Result<Option<P2p>> {
    let dials = cfg.has(Role::Router)
        && cfg
            .router
            .nodes
            .iter()
            .any(|n| n.iroh.is_some() || n.ticket.is_some());
    if !cfg.listen.iroh && !dials {
        return Ok(None);
    }
    std::fs::create_dir_all(&cfg.data_dir)?;
    let key = nurvoice_net::keys::load_or_create_secret_key(&cfg.data_dir.join("iroh.key"))?;
    let mut pc = P2pConfig::new(key);
    pc.relays = relay_policy(cfg)?;
    pc.accept = cfg.listen.iroh;
    Ok(Some(P2p::bind(pc).await?))
}

async fn print_ticket(cfg: &Config, client: &str) -> Result<()> {
    let iroh = if cfg.listen.iroh {
        let key = nurvoice_net::keys::load_or_create_secret_key(&cfg.data_dir.join("iroh.key"))?;
        let relays = match &cfg.listen.relays {
            Relays::List(urls) => urls.clone(),
            _ => Vec::new(),
        };
        Some(IrohAddr {
            endpoint_id: *key.public().as_bytes(),
            relays,
        })
    } else {
        None
    };
    let t = app::ticket(cfg, client, iroh)?;
    println!("{}", t.to_uri());
    Ok(())
}

async fn run(cfg: Config) -> Result<()> {
    let p2p = bind_p2p(&cfg).await?;
    let server = app::build(&cfg, p2p.clone())?;
    log::info!(
        "nurvoice-server {} as {} ({}), roles {:?}",
        env!("CARGO_PKG_VERSION"),
        server.name,
        server.device,
        cfg.roles
    );
    let handler = nurvoice_node::NetHandler::for_router(server.app.clone());
    let listeners = app::listen(&cfg).await?;
    // the serve_* loops end only when aborted (accept errors are logged)
    let mut tasks = tokio::task::JoinSet::new();
    if let Some(l) = listeners.http {
        tasks.spawn(nurvoice_net::server::serve_tcp(l, handler.clone()));
    }
    if let Some((l, cert)) = listeners.https {
        tasks.spawn(nurvoice_net::server::serve_tls(
            l,
            cert.acceptor()?,
            handler.clone(),
        ));
    }
    #[cfg(unix)]
    if let Some(l) = listeners.unix {
        tasks.spawn(nurvoice_net::server::serve_unix(l, handler.clone()));
    }
    if cfg.listen.iroh
        && let Some(p) = &p2p
    {
        log::info!("iroh endpoint {}", p.id());
        let (p, h) = (p.clone(), handler.clone());
        tasks.spawn(async move {
            p.serve(h).await;
            Ok(())
        });
    }
    if tasks.is_empty() {
        bail!("no listener configured ([listen] http, https, unix or iroh)");
    }
    let bridge = match cfg.bridge_url() {
        Some(url) => {
            std::fs::create_dir_all(&cfg.data_dir)?;
            let key = nurvoice_node::bridge::worker::load_or_create_key(&cfg.bridge_key_path())?;
            let worker = nurvoice_node::bridge::worker::BridgeWorker::new(
                server.node.clone(),
                key,
                url,
            )
            .map_err(|e| anyhow::anyhow!("bridge: {e}"))?
            .remember_in(&cfg.bridge_key_path().with_extension("done"));
            Some(tokio::spawn(worker.run()))
        }
        None => None,
    };
    let stop = async {
        #[cfg(unix)]
        {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await?;
        Ok::<_, std::io::Error>(())
    };
    tokio::select! {
        r = stop => { r?; log::info!("stopping"); }
        Some(r) = tasks.join_next() => {
            match r {
                Ok(Err(e)) => return Err(e).context("a listener failed"),
                Err(e) => bail!("a listener panicked: {e}"),
                Ok(Ok(())) => bail!("a listener stopped"),
            }
        }
    }
    if let Some(b) = bridge {
        b.abort();
    }
    if let Some(p) = p2p {
        p.close().await;
    }
    if let Some(path) = &cfg.listen.unix {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}
