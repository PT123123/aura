//! The main window as a short-lived worker process (Windows only).
//!
//! The tray daemon is meant to sit in the background forever, but the Slint
//! window brings up winit, a GL rendering context and the font stack on
//! whichever thread first opens a window — roughly 15MB that Slint cannot
//! release while that thread lives (and the platform cannot be re-bound to a
//! fresh thread after the event loop quit). Instead of paying that forever,
//! the daemon spawns **this same binary** with `--ui-worker` whenever the user
//! asks for the window; the worker shows it, ships user actions back to the
//! daemon over a localhost socket, and **exits when the window closes**,
//! returning every byte of the UI runtime to the OS.
//!
//! Failure handling: the worker connects to the socket before it shows
//! anything, so a worker that dies within a few seconds never opened a window
//! — a watchdog in the daemon then re-opens it in-process, exactly like before
//! this module existed.

use crate::errors::Result;
use crate::state::StateStore;
use crate::tray::TrayEvent;
use anyhow::Context;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::{info, warn};

/// The subset of [`TrayEvent`] the main window can send, serialized as one
/// JSON object per line over the localhost socket.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    NextWallpaper,
    ReloadSettings,
    ApplyWallpaper { path: String },
    ApplyWallpaperToMonitor { path: String, monitor_key: String },
    AddFavorite { path: String },
    RemoveWallpaper { path: String },
    ClearBlocklist,
    ForgetMonitorCollections { monitor_key: String },
    ClearMonitorHistory { monitor_key: String },
    ReorderMonitors { order: Vec<String> },
    ReorderWallpapers { order: Vec<String> },
}

impl IpcCommand {
    /// The window events that make sense across the process boundary; the
    /// rest (exit, tray-only plumbing) are dropped.
    fn from_tray_event(event: &TrayEvent) -> Option<Self> {
        Some(match event {
            TrayEvent::NextWallpaper => IpcCommand::NextWallpaper,
            TrayEvent::ReloadSettings => IpcCommand::ReloadSettings,
            TrayEvent::ApplyWallpaper(path) => IpcCommand::ApplyWallpaper {
                path: path.to_string_lossy().into_owned(),
            },
            TrayEvent::ApplyWallpaperToMonitor(path, monitor_key) => {
                IpcCommand::ApplyWallpaperToMonitor {
                    path: path.to_string_lossy().into_owned(),
                    monitor_key: monitor_key.clone(),
                }
            }
            TrayEvent::AddFavorite(path) => IpcCommand::AddFavorite {
                path: path.to_string_lossy().into_owned(),
            },
            TrayEvent::RemoveWallpaper(path) => IpcCommand::RemoveWallpaper {
                path: path.to_string_lossy().into_owned(),
            },
            TrayEvent::ClearBlocklist => IpcCommand::ClearBlocklist,
            TrayEvent::ForgetMonitorCollections(monitor_key) => {
                IpcCommand::ForgetMonitorCollections {
                    monitor_key: monitor_key.clone(),
                }
            }
            TrayEvent::ClearMonitorHistory(monitor_key) => IpcCommand::ClearMonitorHistory {
                monitor_key: monitor_key.clone(),
            },
            TrayEvent::ReorderMonitors(order) => IpcCommand::ReorderMonitors {
                order: order.clone(),
            },
            TrayEvent::ReorderWallpapers(order) => IpcCommand::ReorderWallpapers {
                order: order.clone(),
            },
            _ => return None,
        })
    }

    fn to_tray_event(self) -> TrayEvent {
        match self {
            IpcCommand::NextWallpaper => TrayEvent::NextWallpaper,
            IpcCommand::ReloadSettings => TrayEvent::ReloadSettings,
            IpcCommand::ApplyWallpaper { path } => TrayEvent::ApplyWallpaper(path.into()),
            IpcCommand::ApplyWallpaperToMonitor { path, monitor_key } => {
                TrayEvent::ApplyWallpaperToMonitor(path.into(), monitor_key)
            }
            IpcCommand::AddFavorite { path } => TrayEvent::AddFavorite(path.into()),
            IpcCommand::RemoveWallpaper { path } => TrayEvent::RemoveWallpaper(path.into()),
            IpcCommand::ClearBlocklist => TrayEvent::ClearBlocklist,
            IpcCommand::ForgetMonitorCollections { monitor_key } => {
                TrayEvent::ForgetMonitorCollections(monitor_key)
            }
            IpcCommand::ClearMonitorHistory { monitor_key } => {
                TrayEvent::ClearMonitorHistory(monitor_key)
            }
            IpcCommand::ReorderMonitors { order } => TrayEvent::ReorderMonitors(order),
            IpcCommand::ReorderWallpapers { order } => TrayEvent::ReorderWallpapers(order),
        }
    }
}

/// Where the daemon's IPC server listens, handed to the worker via argv.
#[derive(Debug, Clone)]
pub struct IpcEndpoint {
    pub port: u16,
    pub token: String,
}

/// Liveness of one spawned worker: `alive` flips false once the process exits
/// for any reason, which is also the "the window is gone" signal for the
/// dedup check in the main loop.
pub struct WorkerHandle {
    alive: Arc<AtomicBool>,
}

impl WorkerHandle {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

/// A token good enough for a localhost, same-user handshake.
fn generate_token() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let seed = format!("{nanos}-{}-aura-ui", std::process::id());
    blake3::hash(seed.as_bytes()).to_hex()[..32].to_string()
}

/// Start the daemon-side server on an ephemeral localhost port. Runs for the
/// lifetime of the daemon; every accepted connection is one window process.
pub async fn start_server(event_tx: UnboundedSender<TrayEvent>) -> Result<IpcEndpoint> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("failed to bind the ui-worker IPC listener")?;
    let port = listener.local_addr()?.port();
    let token = generate_token();

    let server_token = token.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _address)) => {
                    let tx = event_tx.clone();
                    let token = server_token.clone();
                    tokio::spawn(async move {
                        handle_connection(stream, &token, tx).await;
                    });
                }
                Err(error) => {
                    warn!(error = %error, "ui-worker IPC listener failed");
                    break;
                }
            }
        }
    });

    info!(port, "ui-worker IPC server listening");
    Ok(IpcEndpoint { port, token })
}

/// One worker connection: the first line must be the token, then one JSON
/// command per line until the worker hangs up (window closed).
async fn handle_connection(
    stream: tokio::net::TcpStream,
    token: &str,
    event_tx: UnboundedSender<TrayEvent>,
) {
    let mut lines = BufReader::new(stream).lines();
    let Ok(Some(first)) = lines.next_line().await else {
        return;
    };
    if first != token {
        warn!("rejected an unauthorized ui-worker connection");
        return;
    }
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(command) = serde_json::from_str::<IpcCommand>(&line) else {
            warn!(line = %line, "ignoring a malformed ui-worker command");
            continue;
        };
        let _ = event_tx.send(command.to_tray_event());
    }
}

/// Spawn the window as a worker process; `None` when spawning itself failed
/// (the caller then opens the window in-process, as it always did).
pub fn spawn_worker_process(
    config_path: &Path,
    endpoint: &IpcEndpoint,
    fallback_tx: UnboundedSender<TrayEvent>,
) -> Option<WorkerHandle> {
    let exe = std::env::current_exe().ok()?;
    let mut command = tokio::process::Command::new(exe);
    command
        .arg("--ui-worker")
        .arg("--ipc-port")
        .arg(endpoint.port.to_string())
        .arg("--ipc-token")
        .arg(&endpoint.token)
        .arg(config_path);

    let mut child = command.spawn().ok()?;
    let alive = Arc::new(AtomicBool::new(true));
    let alive_flag = alive.clone();
    tokio::spawn(async move {
        // The worker connects to the socket before it shows anything, so a
        // fast non-zero exit means no window ever appeared: ask the main loop
        // to open one in-process instead.
        let outcome = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        if let Ok(Ok(status)) = outcome {
            alive_flag.store(false, Ordering::SeqCst);
            if !status.success() {
                warn!("ui worker exited without showing a window; opening the window in-process");
                let _ = fallback_tx.send(TrayEvent::OpenWindowInProcess);
            }
        }
    });
    Some(WorkerHandle { alive })
}

/// The worker process entry point: hydrate state, connect to the daemon, show
/// the window, and exit once it closes.
pub async fn run_worker(
    config_path: &Path,
    ipc_port: Option<u16>,
    ipc_token: Option<&str>,
) -> Result<()> {
    let Some(port) = ipc_port else {
        anyhow::bail!("--ui-worker requires --ipc-port");
    };
    let Some(token) = ipc_token else {
        anyhow::bail!("--ui-worker requires --ipc-token");
    };

    let loaded_config = crate::config::load_from_path_with_warnings(config_path)?;
    let config = loaded_config.config;
    crate::sources::rss::configure_client_proxy(config.proxy.clone());

    // The picker reads process-global state (favorites, blocklist, display
    // memories, orders, usage). In this process they start empty, so hydrate
    // them from the state file the daemon keeps fresh.
    let state_store = StateStore::new(config.state_file.clone());
    let persisted = match state_store.load() {
        Ok(state) => state,
        Err(error) => {
            warn!(error = %error, "ui worker could not load state; starting fresh");
            crate::state::PersistedState::default()
        }
    };
    crate::state::load_blocklist(&persisted.blocked_cache_keys);
    crate::state::load_monitor_profiles(&persisted.monitor_profiles);
    crate::state::load_monitor_order(&persisted.monitor_order);
    crate::state::load_wallpaper_order(&persisted.wallpaper_order);
    crate::state::load_usage(&persisted.wallpaper_usage);

    // Connect before anything shows: failing here exits the process fast so
    // the daemon's watchdog can fall back to an in-process window.
    let write = connect(port, token).await?;

    let (event_tx, event_rx) = unbounded_channel::<TrayEvent>();
    tokio::spawn(pump_events(write, event_rx));

    let backend = crate::wallpaper::default_backend();
    let (monitor_names, monitor_keys) = crate::monitor_display_lists(&*backend);
    let default_wallhaven = config
        .image
        .sources
        .iter()
        .find(|source| matches!(source, crate::config::SourceConfig::Wallhaven { .. }))
        .cloned();

    crate::settings::open_main_window(crate::settings::MainContext {
        config_path: config_path.to_path_buf(),
        reload_tx: event_tx.clone(),
        default_tab: 0,
        picker: Some(crate::wallpaper_picker::PickerContext {
            cache: Arc::new(crate::cache::CacheManager::new(&config)?),
            local_sources: config.image.sources.clone(),
            monitor_names,
            monitor_keys,
            favorites: persisted.favorites.clone(),
            wallpaper_order: crate::state::wallpaper_order_snapshot(),
            usage: crate::state::usage_snapshot(),
            default_wallhaven,
            tray_event_tx: event_tx,
        }),
    });

    // The window owns this process now. First wait for it to actually open
    // (bounded: a worker whose window never appeared is a failure the daemon
    // must fall back from), then for the user to close it.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !crate::settings::main_window_open() {
        if std::time::Instant::now() > deadline {
            anyhow::bail!("the ui worker's window never opened");
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    while crate::settings::main_window_open() {
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    info!("ui worker finished");
    Ok(())
}

async fn connect(port: u16, token: &str) -> Result<OwnedWriteHalf> {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .context("failed to connect to the daemon's ui-worker socket")?;
    let (_read, write) = stream.into_split();
    let mut write = write;
    write
        .write_all(token.as_bytes())
        .await
        .context("failed to send the ui-worker token")?;
    write
        .write_all(b"\n")
        .await
        .context("failed to send the ui-worker token")?;
    Ok(write)
}

/// Ship window events to the daemon as JSON lines. When the daemon is gone
/// (update restart, quit), the window closes too: a UI that cannot reach the
/// wallpaper engine has no reason to stay open.
async fn pump_events(mut write: OwnedWriteHalf, mut rx: UnboundedReceiver<TrayEvent>) {
    while let Some(event) = rx.recv().await {
        let Some(command) = IpcCommand::from_tray_event(&event) else {
            continue;
        };
        let Ok(mut line) = serde_json::to_string(&command) else {
            continue;
        };
        line.push('\n');
        if let Err(error) = write.write_all(line.as_bytes()).await {
            warn!(error = %error, "ui worker lost the daemon connection; closing the window");
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// The window's events survive the IPC round trip unchanged.
    #[test]
    fn tray_events_round_trip_through_ipc_commands() {
        let events = vec![
            TrayEvent::NextWallpaper,
            TrayEvent::ReloadSettings,
            TrayEvent::ApplyWallpaper(PathBuf::from("C:/a b.png")),
            TrayEvent::ApplyWallpaperToMonitor(PathBuf::from("C:/a.png"), "key-1".into()),
            TrayEvent::AddFavorite(PathBuf::from("C:/f.png")),
            TrayEvent::RemoveWallpaper(PathBuf::from("C:/r.png")),
            TrayEvent::ClearBlocklist,
            TrayEvent::ForgetMonitorCollections("k".into()),
            TrayEvent::ClearMonitorHistory("k".into()),
            TrayEvent::ReorderMonitors(vec!["b".into(), "a".into()]),
            TrayEvent::ReorderWallpapers(vec!["b".into(), "a".into()]),
        ];
        for event in events {
            let command = IpcCommand::from_tray_event(&event).expect("should map");
            let json = serde_json::to_string(&command).expect("serializable");
            let parsed: IpcCommand = serde_json::from_str(&json).expect("parses back");
            let round_tripped = parsed.to_tray_event();
            assert_eq!(format!("{round_tripped:?}"), format!("{event:?}"));
        }

        // Tray-only plumbing never crosses the socket.
        assert!(IpcCommand::from_tray_event(&TrayEvent::Exit).is_none());
        assert!(IpcCommand::from_tray_event(&TrayEvent::OpenSettings).is_none());
        assert!(IpcCommand::from_tray_event(&TrayEvent::OpenWindowInProcess).is_none());
    }

    /// A client presenting the right token gets its commands delivered as
    /// tray events; a wrong token is silently ignored.
    #[tokio::test]
    async fn ipc_commands_reach_the_daemon_and_bad_tokens_are_rejected() {
        let (tx, mut rx) = unbounded_channel::<TrayEvent>();
        let endpoint = start_server(tx).await.unwrap();

        let open_client = |token: &str| {
            let port = endpoint.port;
            let token = token.to_string();
            async move {
                let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let (_read, write) = stream.into_split();
                let mut write = write;
                write.write_all(token.as_bytes()).await.unwrap();
                write.write_all(b"\n").await.unwrap();
                write
            }
        };

        let mut write = open_client(&endpoint.token).await;
        write
            .write_all(b"{\"cmd\":\"apply_wallpaper\",\"path\":\"C:/x.png\"}\n")
            .await
            .unwrap();
        write.write_all(b"{\"cmd\":\"next_wallpaper\"}\n").await.unwrap();
        write.flush().await.unwrap();

        let first = rx.recv().await.unwrap();
        assert!(
            matches!(first, TrayEvent::ApplyWallpaper(path) if path == PathBuf::from("C:/x.png"))
        );
        assert!(matches!(rx.recv().await.unwrap(), TrayEvent::NextWallpaper));

        // An unauthorized client's commands must not produce events.
        let mut intruder = open_client("wrong-token").await;
        intruder.write_all(b"{\"cmd\":\"next_wallpaper\"}\n").await.unwrap();
        intruder.flush().await.unwrap();

        // Prove it with a fresh authorized event: it must be the next one.
        let mut write = open_client(&endpoint.token).await;
        write.write_all(b"{\"cmd\":\"reload_settings\"}\n").await.unwrap();
        write.flush().await.unwrap();
        assert!(matches!(rx.recv().await.unwrap(), TrayEvent::ReloadSettings));
    }
}
