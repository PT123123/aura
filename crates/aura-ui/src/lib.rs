//! The aura window worker: the frontend half of aura.
//!
//! The UI lives in the same executable as the tray daemon (`aura.exe`) and is
//! launched as `aura.exe --ui-worker …`. It shows the merged picker/settings
//! window, ships user actions back to the daemon over the token-authenticated
//! localhost socket ([`aura_core::ipc`]), and exits when its window closes —
//! returning the whole Slint/winit/GL runtime to the OS instead of parking it
//! next to the daemon. A window worker must never touch the wallpaper engine
//! directly; everything it wants happens through the daemon.
//!
//! Keeping one executable matters: the window side is not a separate product
//! that can drift or go missing from a deployment, only a different lifetime.

#[cfg(windows)]
mod settings;
#[cfg(windows)]
mod wallpaper_picker;

/// Run the window worker. Called by the daemon binary when it sees
/// `--ui-worker` before any daemon initialisation happens.
#[cfg(windows)]
pub fn run_ui_worker(args: Vec<String>) -> anyhow::Result<()> {
    use std::io::Write;

    // Panic hook only: a window worker failing must be quiet so the daemon
    // and the user are not bothered by dialogs.
    aura_core::crash_ui::install_panic_hook(false);

    if let Err(error) = run(args) {
        let _ = writeln!(std::io::stderr(), "fatal error: {error:#}");
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn run_ui_worker(_args: Vec<String>) -> anyhow::Result<()> {
    anyhow::bail!(
        "the aura window worker is only supported on Windows"
    )
}

#[cfg(windows)]
fn run(args: Vec<String>) -> Result<()> {
    let mut ipc_port: Option<u16> = None;
    let mut ipc_token: Option<String> = None;
    let mut config_arg: Option<String> = None;
    let mut default_tab: i32 = 0;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--version" => {
                println!("{}", aura_core::version::get_version().full_version_number(true));
                return Ok(());
            }
            "--ipc-port" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    anyhow::bail!("--ipc-port needs a value");
                };
                ipc_port = Some(value.parse().context("--ipc-port expects a port number")?);
            }
            "--ipc-token" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    anyhow::bail!("--ipc-token needs a value");
                };
                ipc_token = Some(value.clone());
            }
            "--tab" => {
                index += 1;
                let Some(value) = args.get(index) else {
                    anyhow::bail!("--tab needs a value");
                };
                default_tab = value.parse().context("--tab expects a tab index")?;
            }
            other => {
                if other.starts_with('-') {
                    anyhow::bail!("unknown flag: {other}");
                }
                if config_arg.is_some() {
                    anyhow::bail!("only one config path positional argument is supported");
                }
                config_arg = Some(other.to_string());
            }
        }
        index += 1;
    }

    let Some(port) = ipc_port else {
        anyhow::bail!("the window worker requires --ipc-port");
    };
    let Some(token) = ipc_token else {
        anyhow::bail!("the window worker requires --ipc-token");
    };
    let config_path = config_arg.map_or_else(default_config_path, |arg| std::path::PathBuf::from(arg));
    // Only two tabs remain after the RSS tab was removed; an old --tab 2
    // shortcut must still land on the settings page instead of a blank body.
    default_tab = default_tab.clamp(0, 1);

    let loaded_config = aura_core::config::load_from_path_with_warnings(&config_path)?;
    let config = loaded_config.config;
    aura_core::logging::init(&config.log_level);
    aura_core::sources::rss::configure_client_proxy(config.proxy.clone());

    // The picker reads process-global state (favorites, blocklist, display
    // memories, orders, usage). In this process those globals start empty, so
    // hydrate them from the state file the daemon keeps fresh.
    let state_store = aura_core::state::StateStore::new(config.state_file.clone());
    let persisted = match state_store.load() {
        Ok(state) => state,
        Err(error) => {
            warn!(error = %error, "window process could not load state; starting fresh");
            aura_core::state::PersistedState::default()
        }
    };
    aura_core::state::load_blocklist(&persisted.blocked_cache_keys);
    aura_core::state::load_monitor_profiles(&persisted.monitor_profiles);
    aura_core::state::load_collection_prefs(&persisted.collection_prefs);
    aura_core::state::load_active_collections(&persisted.active_collections);
    aura_core::state::load_collection_sort_index(persisted.collection_sort_index);
    aura_core::state::load_monitor_order(&persisted.monitor_order);
    aura_core::state::load_wallpaper_order(&persisted.wallpaper_order);
    aura_core::state::load_usage(&persisted.wallpaper_usage);

    // Connect before anything shows: failing here exits the process fast,
    // which is all the daemon needs to see.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the window process runtime")?;
    let connection = rt.block_on(aura_core::ipc::connect(port, &token))?;

    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<aura_core::tray::TrayEvent>();
    // A current_thread runtime only executes its tasks inside `block_on`, so
    // the socket pump and the daemon watcher get their own driver thread; the
    // main thread only polls the window state.
    std::thread::spawn(move || {
        rt.block_on(async move {
            tokio::select! {
                _ = pump_events(connection.write, event_rx) => {}
                _ = watch_daemon(connection.read) => {}
            }
        });
    });

    let backend = aura_core::wallpaper::default_backend();
    let (monitor_names, monitor_keys) = aura_core::wallpaper::monitor_display_lists(&*backend);
    let default_wallhaven = config
        .image
        .sources
        .iter()
        .find(|source| matches!(source, aura_core::config::SourceConfig::Wallhaven { .. }))
        .cloned();

    settings::open_main_window(settings::MainContext {
        config_path,
        reload_tx: event_tx.clone(),
        default_tab,
        picker: Some(wallpaper_picker::PickerContext {
            cache: std::sync::Arc::new(aura_core::cache::CacheManager::new(&config)?),
            local_sources: config.image.sources.clone(),
            monitor_names,
            monitor_keys,
            favorites: persisted.favorites.clone(),
            wallpaper_order: aura_core::state::wallpaper_order_snapshot(),
            usage: aura_core::state::usage_snapshot(),
            default_wallhaven,
            browse_memory_path: config.state_file.with_file_name("remote_browse.json"),
            tray_event_tx: event_tx,
        }),
    });

    // The window owns this process now. First wait for it to actually open
    // (bounded: a window that never appeared is a failure the daemon treats
    // as a dead worker), then for the user to close it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !settings::main_window_open() {
        if std::time::Instant::now() > deadline {
            anyhow::bail!("the window never opened");
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    while settings::main_window_open() {
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    info!("window worker finished");
    Ok(())
}

fn default_config_path() -> std::path::PathBuf {
    dirs::home_dir()
        .expect("failed to resolve home directory")
        .join(".config")
        .join("aura.hcl")
}

/// Ship window events to the daemon as JSON lines. When the daemon is gone
/// (update restart, quit), the window closes too: a UI that cannot reach the
/// wallpaper engine has no reason to stay open.
#[cfg(windows)]
async fn pump_events(
    mut write: tokio::net::tcp::OwnedWriteHalf,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<aura_core::tray::TrayEvent>,
) {
    use aura_core::ipc::IpcCommand;
    use tokio::io::AsyncWriteExt;

    while let Some(event) = rx.recv().await {
        let Some(command) = IpcCommand::from_tray_event(&event) else {
            continue;
        };
        let Ok(mut line) = serde_json::to_string(&command) else {
            continue;
        };
        line.push('\n');
        if let Err(error) = write.write_all(line.as_bytes()).await {
            warn!(error = %error, "window process lost the daemon connection; closing the window");
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
            break;
        }
    }
}

/// Watch the daemon side of the socket. When the daemon goes away (quit,
/// update restart, crash) the read half sees EOF, and the window closes: a
/// UI that cannot reach the wallpaper engine has no reason to stay open.
#[cfg(windows)]
async fn watch_daemon(read: tokio::net::tcp::OwnedReadHalf) {
    use tokio::io::AsyncBufReadExt;

    let mut lines = tokio::io::BufReader::new(read).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                // `show <tab>` brings the window back; `status <text>` reports
                // the result of an action the daemon just performed; `profiles
                // <json>` keeps the grid's current-wallpaper frames in sync
                // with the daemon's rotation. Anything else is ignored so a
                // protocol addition cannot kill the window.
                if let Some(tab) = line.trim().strip_prefix("show ") {
                    if let Ok(tab) = tab.trim().parse::<i32>() {
                        settings::present_main_window(tab);
                    }
                } else if let Some(status) = line.trim().strip_prefix("status ") {
                    settings::set_status(status.to_string());
                } else if let Some(json) = line.trim().strip_prefix("profiles ") {
                    match serde_json::from_str::<Vec<aura_core::state::MonitorProfile>>(json) {
                        Ok(profiles) => {
                            crate::wallpaper_picker::apply_pushed_monitor_profiles(profiles)
                        }
                        Err(error) => warn!(error = %error, "ignoring malformed pushed profiles"),
                    }
                }
            }
            Ok(None) | Err(_) => {
                warn!("daemon connection closed; closing the window");
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
                return;
            }
        }
    }
}

#[cfg(windows)]
use anyhow::Context;

#[cfg(windows)]
use aura_core::errors::Result;

#[cfg(windows)]
use tracing::{info, warn};
