//! IPC between the tray daemon and the `aura-ui` window process (Windows).
//!
//! The daemon is the long-lived backend; the window is a short-lived frontend
//! process the daemon spawns when the user asks for it. The window ships user
//! actions back as one JSON command per line over a token-authenticated
//! localhost socket; when the window closes, the process exits and every byte
//! of the UI runtime goes back to the OS.

use crate::errors::Result;
use crate::tray::TrayEvent;
use anyhow::Context;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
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
    SetMonitorCollections { monitor_key: String, collections: Vec<String> },
    SetMonitorColor { monitor_key: String, color: String },
    SetMonitorInterval { monitor_key: String, secs: Option<u64> },
    SetCollectionPref { id: String, label: String, interval_secs: Option<u64>, sort_index: Option<i32> },
    SetActiveCollections { collections: Vec<String> },
    SetCollectionSort { index: i32 },
    ClearMonitorHistory { monitor_key: String },
    ReorderMonitors { order: Vec<String> },
    ReorderWallpapers { order: Vec<String> },
}

impl IpcCommand {
    /// The window events that make sense across the process boundary; the
    /// rest (exit, tray-only plumbing) are dropped.
    pub fn from_tray_event(event: &TrayEvent) -> Option<Self> {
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
            TrayEvent::SetMonitorCollections(monitor_key, collections) => {
                IpcCommand::SetMonitorCollections {
                    monitor_key: monitor_key.clone(),
                    collections: collections.clone(),
                }
            }
            TrayEvent::SetMonitorColor(monitor_key, color) => IpcCommand::SetMonitorColor {
                monitor_key: monitor_key.clone(),
                color: color.clone(),
            },
            TrayEvent::SetMonitorInterval(monitor_key, secs) => IpcCommand::SetMonitorInterval {
                monitor_key: monitor_key.clone(),
                secs: *secs,
            },
            TrayEvent::SetCollectionPref { id, label, interval_secs, sort_index } => {
                IpcCommand::SetCollectionPref {
                    id: id.clone(),
                    label: label.clone(),
                    interval_secs: *interval_secs,
                    sort_index: *sort_index,
                }
            }
            TrayEvent::SetActiveCollections(collections) => IpcCommand::SetActiveCollections {
                collections: collections.clone(),
            },
            TrayEvent::SetCollectionSort(index) => IpcCommand::SetCollectionSort { index: *index },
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

    pub fn to_tray_event(self) -> TrayEvent {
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
            IpcCommand::SetMonitorCollections { monitor_key, collections } => {
                TrayEvent::SetMonitorCollections(monitor_key, collections)
            }
            IpcCommand::SetMonitorColor { monitor_key, color } => {
                TrayEvent::SetMonitorColor(monitor_key, color)
            }
            IpcCommand::SetMonitorInterval { monitor_key, secs } => {
                TrayEvent::SetMonitorInterval(monitor_key, secs)
            }
            IpcCommand::SetCollectionPref { id, label, interval_secs, sort_index } => {
                TrayEvent::SetCollectionPref { id, label, interval_secs, sort_index }
            }
            IpcCommand::SetActiveCollections { collections } => {
                TrayEvent::SetActiveCollections(collections)
            }
            IpcCommand::SetCollectionSort { index } => TrayEvent::SetCollectionSort(index),
            IpcCommand::ClearMonitorHistory { monitor_key } => {
                TrayEvent::ClearMonitorHistory(monitor_key)
            }
            IpcCommand::ReorderMonitors { order } => TrayEvent::ReorderMonitors(order),
            IpcCommand::ReorderWallpapers { order } => TrayEvent::ReorderWallpapers(order),
        }
    }
}

/// Where the daemon's IPC server listens, handed to the window process on its
/// command line.
///
/// The window process stays alive (hidden) after the user closes the window,
/// so the daemon needs a way to ask it to come back. `show` holds the write end
/// of the currently connected window's socket; [`IpcEndpoint::send_show`]
/// pushes a one-line `show <tab>` command over it.
#[derive(Debug, Clone)]
pub struct IpcEndpoint {
    pub port: u16,
    pub token: String,
    show: Arc<Mutex<Option<(u64, UnboundedSender<String>)>>>,
}

impl IpcEndpoint {
    /// Ask the running window process to show itself on `tab` (0 = 壁纸,
    /// 1 = RSS, 2 = 设置). Returns false when no window process is connected.
    pub fn send_show(&self, tab: i32) -> bool {
        let Ok(guard) = self.show.lock() else {
            return false;
        };
        let Some((_, tx)) = guard.as_ref() else {
            return false;
        };
        tx.send(format!("show {tab}\n")).is_ok()
    }

    /// Push the daemon's authoritative per-display profiles to the window.
    ///
    /// The window process stays resident and keeps its own copy of the
    /// process-global profiles, so without this it would keep outlining (and
    /// pinning) the wallpaper from whenever it launched instead of the one the
    /// daemon has rotated to since.
    pub fn send_monitor_profiles(&self, profiles: &[crate::state::MonitorProfile]) -> bool {
        let Ok(json) = serde_json::to_string(profiles) else {
            return false;
        };
        let Ok(guard) = self.show.lock() else {
            return false;
        };
        let Some((_, tx)) = guard.as_ref() else {
            return false;
        };
        tx.send(format!("profiles {json}\n")).is_ok()
    }

    /// Push a one-line status message to the connected window so actions the
    /// daemon performed (or rejected) are visible to the user.
    pub fn send_status(&self, text: &str) -> bool {
        let Ok(guard) = self.show.lock() else {
            return false;
        };
        let Some((_, tx)) = guard.as_ref() else {
            return false;
        };
        let clean = text.replace(['\r', '\n'], " ");
        tx.send(format!("status {clean}\n")).is_ok()
    }
}

/// The one executable that plays both roles: the daemon is `aura.exe`, and the
/// window worker is the same file launched with `--ui-worker`.
pub fn ui_executable() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// Liveness of one spawned window process: `alive` flips false once the
/// process exits for any reason, which is also the "the window is gone"
/// signal for the dedup check in the main loop.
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
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("failed to bind the ui IPC listener")?;
    let port = listener.local_addr()?.port();
    let token = generate_token();
    let show = Arc::new(Mutex::new(None));

    let server_token = token.clone();
    let server_show = show.clone();
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _address)) => {
                    let tx = event_tx.clone();
                    let token = server_token.clone();
                    let show = server_show.clone();
                    tokio::spawn(async move {
                        handle_connection(stream, &token, tx, show).await;
                    });
                }
                Err(error) => {
                    warn!(error = %error, "ui IPC listener failed");
                    break;
                }
            }
        }
    });

    info!(port, "ui IPC server listening");
    Ok(IpcEndpoint { port, token, show })
}

/// One window connection: the first line must be the token, then one JSON
/// command per line until the window hangs up (closed).
///
/// The daemon also writes to this socket: `show <tab>` tells a hidden window
/// process to come back. The connection is registered in `show_slot` so
/// [`IpcEndpoint::send_show`] can reach it; registration is removed when the
/// window process disconnects.
async fn handle_connection(
    stream: tokio::net::TcpStream,
    token: &str,
    event_tx: UnboundedSender<TrayEvent>,
    show_slot: Arc<Mutex<Option<(u64, UnboundedSender<String>)>>>,
) {
    static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let Ok(Some(first)) = lines.next_line().await else {
        return;
    };
    if first != token {
        warn!("rejected an unauthorized ui connection");
        return;
    }

    let connection_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
    let (show_tx, mut show_rx) = unbounded_channel::<String>();
    if let Ok(mut slot) = show_slot.lock() {
        *slot = Some((connection_id, show_tx));
    }
    let writer = tokio::spawn(async move {
        while let Some(line) = show_rx.recv().await {
            if write.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(command) = serde_json::from_str::<IpcCommand>(&line) else {
            warn!(line = %line, "ignoring a malformed ui command");
            continue;
        };
        let _ = event_tx.send(command.to_tray_event());
    }

    if let Ok(mut slot) = show_slot.lock() {
        if slot.as_ref().is_some_and(|(id, _)| *id == connection_id) {
            *slot = None;
        }
    }
    let _ = writer.await;
}

/// The two halves of an established window connection.
pub struct IpcConnection {
    /// Carries [`IpcCommand`] lines to the daemon.
    pub write: tokio::net::tcp::OwnedWriteHalf,
    /// The daemon sends nothing today, but this half is what lets the window
    /// notice a dead daemon: an idle socket only reveals a lost peer through
    /// reads (EOF after the daemon's FIN), never through writes.
    pub read: tokio::net::tcp::OwnedReadHalf,
}

/// The window-side half of the handshake: connect to the daemon and present
/// the token.
pub async fn connect(port: u16, token: &str) -> Result<IpcConnection> {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .context("failed to connect to the daemon's ui socket")?;
    let (read, mut write) = stream.into_split();
    write
        .write_all(token.as_bytes())
        .await
        .context("failed to send the ui token")?;
    write
        .write_all(b"\n")
        .await
        .context("failed to send the ui token")?;
    Ok(IpcConnection { write, read })
}

/// Spawn the window worker as `aura.exe --ui-worker`, opening on `tab`.
/// Returns `None` when spawning failed.
pub fn spawn_ui_process(
    config_path: &Path,
    endpoint: &IpcEndpoint,
    tab: i32,
) -> Option<WorkerHandle> {
    let ui_exe = ui_executable()?;
    let mut command = tokio::process::Command::new(ui_exe);
    command
        .arg("--ui-worker")
        .arg("--ipc-port")
        .arg(endpoint.port.to_string())
        .arg("--ipc-token")
        .arg(&endpoint.token)
        .arg("--tab")
        .arg(tab.to_string())
        .arg(config_path);

    let mut child = command.spawn().ok()?;
    let alive = Arc::new(AtomicBool::new(true));
    let alive_flag = alive.clone();
    tokio::spawn(async move {
        let _ = child.wait().await;
        alive_flag.store(false, Ordering::SeqCst);
    });
    Some(WorkerHandle { alive })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            TrayEvent::SetMonitorCollections("k".into(), vec!["dir:d:/pics".into()]),
            TrayEvent::SetMonitorColor("k".into(), "#ff0000".into()),
            TrayEvent::SetMonitorInterval("k".into(), Some(90)),
            TrayEvent::SetCollectionPref {
                id: "dir:d:/pics".into(),
                label: "风景".into(),
                interval_secs: Some(45),
                sort_index: Some(2),
            },
            TrayEvent::SetActiveCollections(vec!["dir:d:/pics".into()]),
            TrayEvent::SetCollectionSort(1),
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
    }

    /// A client presenting the right token gets its commands delivered as
    /// tray events; a wrong token is silently ignored.
    #[tokio::test]
    async fn ipc_commands_reach_the_daemon_and_bad_tokens_are_rejected() {
        let (tx, mut rx) = unbounded_channel::<TrayEvent>();
        let endpoint = start_server(tx).await.unwrap();

        let open_client = |token: String| {
            let port = endpoint.port;
            async move {
                let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let (_read, write) = stream.into_split();
                let mut write = write;
                write.write_all(token.as_bytes()).await.unwrap();
                write.write_all(b"\n").await.unwrap();
                write
            }
        };

        let mut write = open_client(endpoint.token.clone()).await;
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
        let mut intruder = open_client("wrong-token".to_string()).await;
        intruder.write_all(b"{\"cmd\":\"next_wallpaper\"}\n").await.unwrap();
        intruder.flush().await.unwrap();

        // Prove it with a fresh authorized event: it must be the next one.
        let mut write = open_client(endpoint.token.clone()).await;
        write.write_all(b"{\"cmd\":\"reload_settings\"}\n").await.unwrap();
        write.flush().await.unwrap();
        assert!(matches!(rx.recv().await.unwrap(), TrayEvent::ReloadSettings));
    }

    /// The daemon pushes monitor profiles so the resident window can move its
    /// current-wallpaper frame after a rotation it never saw locally.
    #[tokio::test]
    async fn monitor_profiles_are_pushed_to_the_connected_window() {
        use crate::state::MonitorProfile;
        use tokio::time::{sleep, Duration, Instant};

        let (tx, _rx) = unbounded_channel::<TrayEvent>();
        let endpoint = start_server(tx).await.unwrap();

        let stream = tokio::net::TcpStream::connect(("127.0.0.1", endpoint.port))
            .await
            .unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(endpoint.token.as_bytes()).await.unwrap();
        write.write_all(b"\n").await.unwrap();

        let profile = MonitorProfile {
            monitor_key: "key-1".to_string(),
            monitor_name: "测试屏".to_string(),
            current_wallpaper: Some("C:/pics/a.jpg".to_string()),
            ..Default::default()
        };
        // Registration happens on the server task; retry until it is visible.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !endpoint.send_monitor_profiles(std::slice::from_ref(&profile)) {
            assert!(Instant::now() < deadline, "window was never registered");
            sleep(Duration::from_millis(10)).await;
        }

        let mut lines = tokio::io::BufReader::new(read).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let json = line
            .trim()
            .strip_prefix("profiles ")
            .expect("push must be a profiles line");
        let pushed: Vec<MonitorProfile> = serde_json::from_str(json).unwrap();
        assert_eq!(pushed, vec![profile]);
    }
}
