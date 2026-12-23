//! nurvoiced: always-on dictation service (systemd user unit; on Windows
//! started from the Run key, without a console window, logging to a file).
//!
//! Environment for tests: NURVOICE_DATA_DIR (archive root), NURVOICE_CONFIG
//! (config file), NURVOICE_DEVICE_FILTER (grab only keyboards whose name contains it),
//! NURVOICE_PASTE_NAME (name of the virtual paste keyboard), NURVOICE_SOCKET
//! (IPC socket; by default next to the archive when NURVOICE_DATA_DIR is set),
//! NURVOICE_SOUND_SINK (output for the feedback sounds, a null sink in tests;
//! with NURVOICE_DATA_DIR set and no sink the daemon plays no sounds).

// a GUI program on Windows: no console window opens at login
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use nurvoice_base::ports::Options;
use nurvoiced::archive::Archive;
use nurvoiced::config::{Config, ConfigExt, Fallback, Loaded, last_good_path};
use nurvoiced::config_watch::ConfigState;
use nurvoiced::events::Hub;
use nurvoiced::ipc::Daemon;
use nurvoiced::node::{DaemonEngine, HostOptions, NodeHost};
use nurvoiced::service::{Ev, NodeLink, Service, SharedStatus};

fn main() -> Result<()> {
    nurvoice_platform::harden_dll_search();
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("nurvoiced {}", nurvoice_base::VERSION);
        return Ok(());
    }
    nurvoice_base::crash::install("nurvoiced", nurvoice_base::VERSION);
    let mut logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(nurvoice_base::logging::DEFAULT_FILTER));
    // Linux has the journal; elsewhere nobody reads stderr
    let to_file = nurvoice_base::paths::log_dir().and_then(|dir| match nurvoice_platform::logfile::open(&dir, "nurvoiced.log") {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!("log file in {}: {e}", dir.display());
            None
        }
    });
    let logs_to_file = to_file.is_some();
    if let Some(f) = to_file {
        logger.target(env_logger::Target::Pipe(Box::new(f)));
    }
    logger.init();
    for (dir, e) in nurvoice_base::paths::make_private() {
        log::warn!("{} stays readable for other users: {e}", dir.display());
    }
    let r = run();
    if logs_to_file && let Err(e) = &r {
        log::error!("{e:#}");
    }
    r
}

fn run() -> Result<()> {
    // before any thread exists; the control loop saves recordings in progress
    // when a shutdown signal arrives
    let signals = nurvoice_platform::block_shutdown_signals()?;

    let loaded = Loaded::load();
    let (cfg, access) = loaded.runtime();
    let Loaded { config: running, error: config_error, fallback } = loaded;
    // notifications and messages for the app in the interface language
    nurvoice_base::i18n::set_language(&cfg.ui_language_code());
    nurvoice_base::overlay::set_still(cfg.reduce_motion);
    if std::env::args().nth(1).as_deref() == Some("--list-keyboards") {
        for k in nurvoice_platform::list_keyboards(&cfg.keyboards)? {
            println!("{}  {:<40} {}", k.id, k.name, if k.grab { "GRAB" } else { "-" });
        }
        return Ok(());
    }
    let source = if fallback == Fallback::LastGood { last_good_path(&Config::path()) } else { Config::path() };
    for key in cfg.deprecated_keys() {
        log::warn!("{}: `{key}` is no longer supported and is ignored", source.display());
    }
    if cfg.ai.active() && cfg.ai.unencrypted() {
        log::warn!("the ai provider is reached over http://: recordings and the key cross the network unencrypted");
    }
    // the socket is the single-instance lock: bind it before taking the keyboards
    let addr = nurvoice_ipc::default_addr();
    let server = nurvoice_ipc::Server::bind(&addr).with_context(|| format!("IPC socket {addr}"))?;

    let (tx, rx) = channel::<Ev>();
    let status: SharedStatus = Arc::new(Mutex::new(nurvoice_base::ipc::StatusInfo {
        config_restricted: fallback != Fallback::None,
        ..Default::default()
    }));

    let (hk_tx, hk_rx) = channel();
    let keyboards = match std::env::var("NURVOICE_DEVICE_FILTER") {
        Ok(f) => vec![f],
        Err(_) => cfg.keyboards.clone(),
    };
    let bindings = cfg.bindings()?;
    let sound_target = std::env::var("NURVOICE_SOUND_SINK").ok().filter(|s| !s.is_empty());
    // a test run on its own archive plays on the real speakers only when it names an output
    let test_run = std::env::var_os("NURVOICE_DATA_DIR").is_some();
    let opts = Options {
        keyboards,
        bindings,
        // a test's own keyboards are not the user's: they stay grabbed while the real screen is locked
        follow_session: !cfg.keyboards_when_locked && std::env::var_os("NURVOICE_DEVICE_FILTER").is_none(),
        overlay: cfg.overlay,
        notify: cfg.notify,
        paste: cfg.snippet_paste,
        sounds: cfg.sounds && (sound_target.is_some() || !test_run),
        sound_target,
        echo_reference: cfg.meeting_sink.clone(),
    };
    let platform = nurvoice_platform::native(&opts)?;
    let last_crash = nurvoice_base::crash::last_unseen(&nurvoice_base::paths::crash_dir(), std::time::SystemTime::now());
    if let Some(c) = &last_crash {
        log::warn!("last crash: {} {} at {}: {} ({})", c.program, c.version, c.time, c.message, c.file);
    }
    let hub = Hub::new(status.clone(), platform.hotkeys.watch(), platform.overlay.watch(), last_crash);
    hub.set_model(cfg.model.clone());
    let config_state = config_error.map_or(ConfigState::Fine, ConfigState::Broken);
    hub.set_config_state(config_state.clone());
    // a typo made while it runs shows up at once; what runs stays as it is
    let _config_watch = {
        let hub = hub.clone();
        nurvoiced::config_watch::start(Config::path(), running, config_state, move |s| hub.set_config_state(s))
    };
    if !cfg.model.exists() {
        log::warn!("no speech model at {}: dictations cannot be transcribed until one is downloaded", cfg.model.display());
    }
    let service = Service::new(cfg.clone(), access, tx.clone(), hub.clone(), platform, hk_tx)?;
    // the node API for the phone and other devices; a failure costs only it
    let node = if cfg.node.enabled {
        let link = Arc::new(NodeLink::new(tx.clone()).with_status(status.clone()));
        let engine = Arc::new(DaemonEngine::new(link.clone(), cfg.asr_params(), cfg.asr_child().model_name(), cfg.speaker_model.clone()));
        let opts = HostOptions {
            archive_root: Archive::default_root(),
            settings: cfg.node.clone(),
            engine: Some(engine),
            daemon: Some(link),
            watch: Some(hub.archive_watch()),
        };
        NodeHost::start(opts).map(Arc::new).map_err(|e| log::error!("node API: {e:#}")).ok()
    } else {
        None
    };
    let service = service.with_node(node.as_ref().map(|n| n.node().clone()));
    if let Some(n) = &node {
        n.install_placement();
        hub.watch_net(n.net().clone());
    }
    let fwd = tx.clone();
    thread::Builder::new().name("hotkey-fwd".into()).spawn(move || {
        for hk in hk_rx {
            if fwd.send(Ev::Hotkey(hk)).is_err() {
                return;
            }
        }
    })?;

    let daemon = Arc::new(
        Daemon::new(Archive::open(&Archive::default_root())?, tx.clone(), status, cfg.asr_params())
            .with_access(access)
            .with_ai(cfg.ai.clone(), cfg.prompt_context())
            .with_asr_config(&cfg)
            .with_node(node.clone())
            .with_hub(hub.clone()),
    );
    server.spawn_local(daemon)?;

    let sig_tx = tx.clone();
    signals.on_signal(move || {
        let _ = sig_tx.send(Ev::Shutdown);
    })?;
    // the symbol shows from here on: the daemon answers and its hotkeys are set up
    let tray = if cfg.tray { nurvoiced::tray::start(&hub, tx.clone()) } else { None };
    drop(tx);

    // from here on the keyboards are ours: systemd restarts a service that stops answering
    #[cfg(target_os = "linux")]
    nurvoice_platform::linux::watchdog::start();
    let language = cfg.asr_params().language.unwrap_or_else(|| nurvoice_base::lang::AUTO.into());
    log::info!("nurvoiced ready (model {}, language {language}, socket {addr})", cfg.model.display());
    let r = service.run(rx);
    // takes the symbol off before the process ends (Windows leaves a dead one otherwise)
    drop(tray);
    nurvoice_ipc::remove_socket(&addr);
    r
}
