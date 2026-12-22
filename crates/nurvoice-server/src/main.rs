//! `nurvoice-server init <gateway|gpu|home|cloud> [--out <file>]`
//! `nurvoice-server [--config <file>] [--roles worker,router,cache,collection] [--check] [--ticket <client>]`
//! `nurvoice-server [--config <file>] tester add <name> [--qr <file>|-] | revoke <name> | list`
//!
//! Without `--config` the file named by `NURVOICE_SERVER_CONFIG` is read,
//! else `/etc/nurvoice-server/server.toml`. `--roles` overrides the roles
//! of the file. `--check` validates the configuration; `--ticket` prints
//! the pairing link for a client of `[[tokens]]`.
//!
//! `tester` edits the table of testers ([`nurvoice_server::testers`]) and
//! needs no running server; a running one takes the change over with its
//! next request, or at once on SIGHUP. `tester add` prints the pairing
//! ticket of a fresh token, this once: the table keeps only its hash.
//! `--qr <file>` also writes the ticket as a QR picture (PNG); `--qr -`
//! sends the picture to stdout and the text to stderr.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use nurvoice_net::p2p::{P2p, P2pConfig};
use nurvoice_net::relay::RelayPolicy;
use nurvoice_proto::pairing::IrohAddr;
use nurvoice_server::app;
use nurvoice_server::config::{Config, Profile, Relays, Role};
use nurvoice_server::testers::{self, TesterTable};

const USAGE: &str = "usage: nurvoice-server init <gateway|gpu|home|cloud> [--out <file>]\n       nurvoice-server [--config <file>] [--roles worker,router,cache,collection] [--check] [--ticket <client>]\n       nurvoice-server [--config <file>] tester add <name> [--qr <file>|-] | revoke <name> | list";

/// Use the shipped examples verbatim. Never truncate an existing config
/// or follow a symlink: the operator may later add credentials to it.
fn init(mut args: impl Iterator<Item = String>) -> Result<()> {
    let text = match args.next().context(USAGE)?.as_str() {
        "gateway" => include_str!("../../../deploy/server/server.gateway.example.toml"),
        "gpu" => include_str!("../../../deploy/server/server.gpu.example.toml"),
        "home" => include_str!("../../../deploy/server/server.home.example.toml"),
        "cloud" => include_str!("../../../deploy/server/server.cloud.example.toml"),
        other => bail!("unknown profile {other:?}\n{USAGE}"),
    };
    let path = match args.next().as_deref() {
        None => PathBuf::from("server.toml"),
        Some("--out") => PathBuf::from(args.next().context(USAGE)?),
        Some(a) => bail!("unexpected argument {a:?}\n{USAGE}"),
    };
    if let Some(a) = args.next() {
        bail!("unexpected argument {a:?}\n{USAGE}");
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    println!("wrote {}", path.display());
    Ok(())
}

enum TesterCmd {
    Add { name: String, qr: Option<PathBuf> },
    Revoke { name: String },
    List,
}

/// What follows the word `tester` on the command line.
fn tester_cmd(mut args: impl Iterator<Item = String>) -> Result<TesterCmd> {
    let cmd = match args.next().context(USAGE)?.as_str() {
        "add" => {
            let (mut name, mut qr) = (None, None);
            while let Some(a) = args.next() {
                match a.as_str() {
                    "--qr" => qr = Some(PathBuf::from(args.next().context(USAGE)?)),
                    _ if name.is_none() => name = Some(a),
                    _ => bail!("unexpected argument {a:?}\n{USAGE}"),
                }
            }
            return Ok(TesterCmd::Add {
                name: name.context(USAGE)?,
                qr,
            });
        }
        "revoke" => TesterCmd::Revoke {
            name: args.next().context(USAGE)?,
        },
        "list" => TesterCmd::List,
        other => bail!("tester {other}: add, revoke or list\n{USAGE}"),
    };
    if let Some(a) = args.next() {
        bail!("unexpected argument {a:?}\n{USAGE}");
    }
    Ok(cmd)
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(nurvoice_base::logging::DEFAULT_FILTER)).init();
    let mut config_path = std::env::var_os("NURVOICE_SERVER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/nurvoice-server/server.toml"));
    let (mut roles, mut check, mut ticket, mut tester) = (None, false, None, None);
    let mut args = std::env::args().skip(1).peekable();
    if args.next_if(|a| a == "init").is_some() {
        return init(args);
    }
    while let Some(a) = args.next() {
        match a.as_str() {
            "tester" => {
                tester = Some(tester_cmd(&mut args)?);
                break;
            }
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
                println!("nurvoice-server {}", nurvoice_base::VERSION);
                return Ok(());
            }
            _ => bail!("unexpected argument {a:?}\n{USAGE}"),
        }
    }
    let cfg = Config::load_with_roles(&config_path, roles)?;
    if check {
        if !cfg!(feature = "worker") && cfg.has(Role::Worker) {
            let what = match cfg.profile {
                Some(Profile::Gpu) => "profile gpu",
                Some(Profile::Home) => "profile home",
                Some(Profile::Cloud) => "profile cloud",
                _ => "the worker role",
            };
            bail!("this binary cannot run {what}: it lacks the worker feature; use the full server build");
        }
        println!("configuration ok: roles {:?}", cfg.roles);
        return Ok(());
    }
    if let Some(cmd) = tester {
        return run_tester(&cfg, cmd);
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

/// The server's iroh address for a pairing ticket, when it listens there.
fn iroh_addr(cfg: &Config) -> Result<Option<IrohAddr>> {
    if !cfg.listen.iroh {
        return Ok(None);
    }
    let key = nurvoice_net::keys::load_or_create_secret_key(&cfg.data_dir.join("iroh.key"))?;
    let relays = match &cfg.listen.relays {
        Relays::List(urls) => urls.clone(),
        _ => Vec::new(),
    };
    Ok(Some(IrohAddr {
        endpoint_id: *key.public().as_bytes(),
        relays,
    }))
}

async fn print_ticket(cfg: &Config, client: &str) -> Result<()> {
    let t = app::ticket(cfg, client, iroh_addr(cfg)?)?;
    println!("{}", t.to_uri());
    Ok(())
}

/// The limits of `[testers]` in a line, for the operator.
fn tester_limits(cfg: &Config) -> String {
    let t = &cfg.testers;
    format!(
        "{} jobs at once, uploads up to {} MB, {} min of audio per day (UTC), results kept for {} s",
        t.max_active_jobs, t.max_upload_mb, t.max_audio_minutes_per_day, t.keep_finished_secs
    )
}

/// Writes the QR picture for the owner alone: it holds the token. A file
/// that is there is replaced, not written into, so it cannot keep wider
/// rights, and a link at that place is not followed.
fn write_qr(path: &Path, png: &[u8]) -> Result<()> {
    nurvoice_net::keys::write_private(path, png)
        .with_context(|| format!("writing {}", path.display()))
}

/// The table is its owner's alone. Written as another user than the one
/// the data directory belongs to, the server cannot read it, and then lets
/// no tester in.
fn warn_if_not_the_servers(table: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dir = match table.parent() {
            Some(d) if !d.as_os_str().is_empty() => d,
            _ => Path::new("."),
        };
        if let (Ok(f), Ok(d)) = (std::fs::metadata(table), std::fs::metadata(dir))
            && f.uid() != d.uid()
        {
            eprintln!(
                "warning: {} now belongs to user {}, its directory to user {}. If the server \
                 runs as that user it cannot read the table and lets no tester in: run this \
                 command as the server's user, or hand the file over to it.",
                table.display(),
                f.uid(),
                d.uid()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = table;
}

fn run_tester(cfg: &Config, cmd: TesterCmd) -> Result<()> {
    if cfg.profile == Some(Profile::Cloud) {
        bail!("profile cloud accepts grants, not testers; use profile gpu for testers");
    }
    if !app::takes_testers(cfg) {
        bail!(
            "testers need a server whose one role is worker: a router would hand their jobs \
             to other nodes without their limits, and an archive or a cache is no place for guests"
        );
    }
    // from reading the table to writing it: a second command waits
    let _lock = testers::lock(&cfg.testers_file())?;
    let mut table = TesterTable::load(&cfg.testers_file())?;
    let now = testers::unix_now();
    match cmd {
        TesterCmd::List => {
            println!("limits: {}", tester_limits(cfg));
            for t in table.testers() {
                println!("{}\t{}\tadded {}", t.name, t.client_id(), testers::utc_date(t.added));
            }
            if table.testers().is_empty() {
                println!("no testers in {}", table.path().display());
            }
        }
        TesterCmd::Revoke { name } => {
            let gone = table.revoke(&name, now)?;
            table.save(now)?;
            warn_if_not_the_servers(table.path());
            println!(
                "tester {name} revoked (client {}); a running server drops it with its next \
                 request, or at once on SIGHUP",
                gone.client_id()
            );
        }
        TesterCmd::Add { name, qr } => {
            let taken: Vec<&str> = cfg.tokens.iter().map(|t| t.client.as_str()).collect();
            let token = table.add(&name, &taken, now)?;
            let id = table.get(&name).expect("just added").client_id();
            // everything that can fail comes before the table is written
            let ticket = app::ticket_for_token(cfg, token, iroh_addr(cfg)?)?;
            let to_stdout = qr.as_deref() == Some(Path::new("-"));
            let picture = match &qr {
                Some(_) => Some(nurvoice_server::qr::png(&ticket.to_uri())?),
                None => None,
            };
            if let (Some(path), Some(png), false) = (&qr, &picture, to_stdout) {
                write_qr(path, png)?;
            }
            table.save(now)?;
            warn_if_not_the_servers(table.path());
            // with the picture on stdout the text goes to stderr
            let mut text: Box<dyn Write> = if to_stdout {
                Box::new(std::io::stderr())
            } else {
                Box::new(std::io::stdout())
            };
            writeln!(text, "tester {name} added (client {id})")?;
            writeln!(text, "limits: {}", tester_limits(cfg))?;
            writeln!(text, "link: {}", ticket.to_uri())?;
            writeln!(text, "code: {}", ticket.encode())?;
            if let (Some(path), false) = (&qr, to_stdout) {
                writeln!(text, "qr:   {}", path.display())?;
            }
            writeln!(
                text,
                "The ticket holds the token and is shown this once; the server keeps only its hash."
            )?;
            if let (Some(png), true) = (&picture, to_stdout) {
                let mut out = std::io::stdout().lock();
                out.write_all(png)?;
                out.flush()?;
            }
        }
    }
    Ok(())
}

async fn run(cfg: Config) -> Result<()> {
    let lock = app::lock_data_dir(&cfg)?;
    let p2p = bind_p2p(&cfg).await?;
    let server = app::build_locked(&cfg, p2p.clone(), lock)?;
    log::info!(
        "nurvoice-server {} as {} ({}), roles {:?}",
        nurvoice_base::VERSION,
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
    tokio::pin!(stop);
    // SIGHUP: look at the testers table now. Requests do that anyway; the
    // signal ends a revoked tester's jobs without waiting for one.
    #[cfg(unix)]
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    loop {
        let reload = async {
            #[cfg(unix)]
            hup.recv().await;
            #[cfg(not(unix))]
            std::future::pending::<()>().await;
        };
        tokio::select! {
            r = &mut stop => { r?; log::info!("stopping"); break; }
            Some(r) = tasks.join_next() => {
                match r {
                    Ok(Err(e)) => return Err(e).context("a listener failed"),
                    Err(e) => bail!("a listener panicked: {e}"),
                    Ok(Ok(())) => bail!("a listener stopped"),
                }
            }
            _ = reload => {
                log::info!("SIGHUP: looking at the testers table");
                server.tokens.refresh();
            }
        }
    }
    if let Some(b) = bridge {
        b.abort();
    }
    if let Some(p) = p2p {
        p.close().await;
    }
    if let Some(path) = cfg.listen.unix_path() {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}
