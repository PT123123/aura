#![cfg_attr(windows, windows_subsystem = "windows")]

//! The aura daemon: the long-lived backend. Tray, scheduler, image sources,
//! rotation, the wallpaper backends and the window worker live in this one
//! executable. The window is a second process of `aura.exe` started with
//! `--ui-worker` (see `aura_core::ipc`); it reuses the same binary and the same
//! code instead of shipping a separate `aura-ui.exe` that could drift or go
//! missing from a deployment.

use anyhow::Context;
use std::collections::{HashMap, HashSet};
#[cfg(not(target_os = "macos"))]
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

use aura_core::cache::CacheManager;
use aura_core::config::{load_from_path_with_warnings, ConfigWarning, RendererMode, ShaderConfig};
use aura_core::errors::Result;
use aura_core::installer::{SquirrelEvent, StartupRegistrationStatus};
use aura_core::renderer::{RendererEvent, ShaderRenderer};
use aura_core::rotation::RotationManager;
use aura_core::scheduler::{Scheduler, SchedulerEvent};
use aura_core::sources::{
    build_sources, ImageCandidate, ImageSource, Origin, RemoteCacheIndex, SourceKind,
};
use aura_core::state::{PersistedState, StateStore};
use aura_core::tray::{format_config_duration, SessionStats, TrayEvent};
use aura_core::updater::{RestartContext, UpdateTrigger, UpdaterEvent, UpdaterStatus};
use aura_core::wallpaper;

/// The window's IPC endpoint, installed once at startup.
///
/// Persisting state is the point where every monitor-profile change becomes
/// authoritative (a switch, a manual apply, a binding edit, a delete). Pushing
/// the snapshot from `persist_state` keeps the resident window process in sync
/// without threading the endpoint through every caller.
static UI_ENDPOINT: OnceLock<aura_core::ipc::IpcEndpoint> = OnceLock::new();
use dirs as aura_core_dirs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveMode {
    Image,
    Shader,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReloadRendererAction {
    KeepImageMode,
    KeepCurrentShader,
    StartShader(ShaderConfig),
    ApplyShaderConfig(ShaderConfig),
    StopShader,
}

#[derive(Debug)]
struct CliOptions {
    config_path: PathBuf,
    tray_enabled: bool,
    debug_terminal: bool,
    print_version: bool,
    squirrel_event: Option<SquirrelEvent>,
}

#[cfg(not(target_os = "macos"))]
fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    // The window worker is the same executable in a different lifetime. It
    // must be dispatched before the daemon runtime exists: creating a second
    // Tokio runtime from inside this one panics, and the worker owns the
    // Slint/GL event loop itself.
    #[cfg(windows)]
    if args.iter().any(|arg| arg == "--ui-worker") {
        let forwarded = args
            .into_iter()
            .filter(|arg| arg != "--ui-worker")
            .collect();
        if let Err(error) = aura_ui::run_ui_worker(forwarded) {
            let _ = writeln!(std::io::stderr(), "fatal error: {error:#}");
            std::process::exit(1);
        }
        return;
    }

    let debug_requested = aura_core::debug_capture::is_debug_requested(&args);
    let _debug_capture = if debug_requested {
        match aura_core::debug_capture::DebugCapture::init() {
            Ok(capture) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "debug logging enabled: {}",
                    capture.path().display()
                );
                Some(capture)
            }
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "failed to initialize debug logging: {error:#}"
                );
                None
            }
        }
    } else {
        None
    };
    aura_core::crash_ui::install_panic_hook(debug_requested);
    if let Err(error) = aura_core::crash_capture::install() {
        let _ = writeln!(
            std::io::stderr(),
            "failed to initialize native crash capture: {error:#}"
        );
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "failed to start the daemon runtime: {error:#}");
            std::process::exit(1);
        }
    };

    if let Err(error) = runtime.block_on(run(args, debug_requested)) {
        let _ = writeln!(std::io::stderr(), "fatal error: {error:#}");
        aura_core::crash_ui::show_fatal_error_dialog(&format!("{error:#}"));
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
fn main() {
    macos_app::run();
}

async fn run(args: Vec<String>, debug_requested: bool) -> Result<()> {
    write_startup_stage(debug_requested, "parse_cli_options");
    let options = parse_cli_options(&args)?;

    write_startup_stage(debug_requested, "handle_squirrel_event");
    let relaunch_args: Vec<String> = args
        .iter()
        .filter(|arg| SquirrelEvent::from_flag(arg).is_none())
        .cloned()
        .collect();
    let launched_from_squirrel_firstrun = options.squirrel_event == Some(SquirrelEvent::Firstrun);

    if aura_core::installer::handle_squirrel_event(options.squirrel_event)? {
        return Ok(());
    }

    if !options.debug_terminal {
        ensure_debug_console(&options)?;
    }
    if options.print_version {
        print_version_banner();
        return Ok(());
    }

    let mut _single_instance_guard: Option<aura_core::tray::SingleInstanceGuard> = None;
    #[cfg(target_os = "macos")]
    {
        _single_instance_guard = match aura_core::tray::try_acquire_single_instance()? {
            Some(guard) => Some(guard),
            None => {
                let _ = writeln!(
                    std::io::stderr(),
                    "another Aura instance is already running; activating it"
                );
                macos_app::activate_existing_instance();
                return Ok(());
            }
        };
    }

    let config_path = options.config_path.clone();
    write_startup_stage(debug_requested, "ensure_config_exists");
    let created = ensure_config_exists(&config_path)?;

    write_startup_stage(debug_requested, "load_config");
    let loaded_config = load_from_path_with_warnings(&config_path)?;
    let mut config = loaded_config.config;
    write_startup_stage(debug_requested, "init_tracing");
    aura_core::logging::init(&config.log_level);
    log_config_warnings(&loaded_config.warnings);
    write_startup_stage(debug_requested, "ensure_startup_registered");
    match aura_core::installer::ensure_startup_registered() {
        Ok(StartupRegistrationStatus::SkippedNotInstalled) => {
            info!("startup registration check skipped: app is not running from a managed package install");
        }
        Ok(StartupRegistrationStatus::AlreadyRegistered) => {
            info!("startup registration already present");
        }
        Ok(StartupRegistrationStatus::RegisteredNow) => {
            info!("startup registration was missing and has been restored");
        }
        Ok(StartupRegistrationStatus::ApprovalRequired) => {
            warn!("login startup requires approval in System Settings");
        }
        Err(error) => {
            warn!(error = %error, "failed to enforce startup registration");
        }
    }
    write_startup_stage(debug_requested, "runtime_started");
    if created {
        info!(path = %config_path.display(), "created default config");
    }
    info!(path = %config_path.display(), "loaded config");

    // Register the proxy before the first remote request. The shared HTTP
    // client re-reads this value on every use, so a later reload also applies.
    aura_core::sources::rss::configure_client_proxy(config.proxy.clone());

    let mut cache = Arc::new(CacheManager::new(&config)?);

    let mut sources = build_sources(&config, cache.clone())?;

    // Background source refresh plumbing (Windows). The tray must appear
    // immediately, so the network refresh (RSS + Wallhaven can take seconds,
    // or the full timeout when the proxy is down) runs here instead of between
    // process start and the tray icon. The same channel also serves later
    // periodic reloads, keeping the event loop free to answer tray clicks.
    #[cfg(windows)]
    let (background_refresh_tx, background_refresh_rx_raw) =
        tokio::sync::mpsc::unbounded_channel();
    #[cfg(windows)]
    let mut background_refresh_rx = Some(background_refresh_rx_raw);
    #[cfg(not(windows))]
    let mut background_refresh_rx: Option<
        tokio::sync::mpsc::UnboundedReceiver<Result<Vec<ImageCandidate>>>,
    > = None;
    let mut background_refresh_in_flight = false;
    let mut startup_refresh_done = false;
    let mut state_store = StateStore::new(config.state_file.clone());

    let persisted_state = match state_store.load() {
        Ok(state) => state,
        Err(error) => {
            warn!(error = %error, "failed to load state, starting fresh");
            PersistedState::default()
        }
    };
    let mut favorites: Vec<String> = persisted_state.favorites.clone();
    aura_core::state::load_blocklist(&persisted_state.blocked_cache_keys);
    aura_core::state::load_wallpaper_order(&persisted_state.wallpaper_order);
    aura_core::state::load_usage(&persisted_state.wallpaper_usage);
    if !persisted_state.blocked_cache_keys.is_empty() {
        info!(
            count = persisted_state.blocked_cache_keys.len(),
            "restored deleted-wallpaper blocklist"
        );
    }
    aura_core::state::load_monitor_profiles(&persisted_state.monitor_profiles);
    aura_core::state::load_collection_prefs(&persisted_state.collection_prefs);
    aura_core::state::load_active_collections(&persisted_state.active_collections);
    aura_core::state::load_collection_sort_index(persisted_state.collection_sort_index);
    aura_core::state::load_monitor_order(&persisted_state.monitor_order);
    if !persisted_state.monitor_order.is_empty() {
        info!(
            order = %persisted_state.monitor_order.join(" > "),
            "restored display order"
        );
    }
    if !persisted_state.monitor_profiles.is_empty() {
        info!(
            displays = persisted_state.monitor_profiles.len(),
            "restored per-display collections and switch history"
        );
    }

    let mut local_images_count = 0_u64;
    let mut remote_images_count = 0_u64;
    let mut rotation = RotationManager::new();

    #[cfg(not(windows))]
    {
        let initial_candidates = refresh_all_sources(&mut sources).await?;
        (local_images_count, remote_images_count) = count_images_by_origin(&initial_candidates);
        rotation.rebuild_pool(initial_candidates);
        rotation.restore_state(&persisted_state);
    }
    #[cfg(windows)]
    {
        spawn_full_refresh_task(
            &config,
            &cache,
            &background_refresh_tx,
            &mut background_refresh_in_flight,
        );
    }
    let mut updater_runtime = aura_core::updater::initialize(&config.updater, relaunch_args.clone());
    let mut updater_event_rx = updater_runtime.take_event_receiver();
    let mut updater_restart_context = updater_runtime.restart_context();
    let mut updater_operation_in_progress = false;
    let mut restart_pending_on_next_switch = false;
    let mut startup_update_check_deadline = None;
    let mut updater_interval = updater_runtime.check_interval().map(|check_interval| {
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + check_interval, check_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval
    });
    let initial_shader_name = if config.renderer == RendererMode::Shader {
        config
            .shader
            .as_ref()
            .map(|shader| shader.name.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let session_stats = Arc::new(SessionStats::new(
        format_config_duration(config.image.timer),
        format_config_duration(config.image.remote_update_timer),
        updater_runtime.status().label().to_string(),
        initial_shader_name,
    ));
    session_stats.set_total_images(local_images_count + remote_images_count);

    let (tray_event_tx, mut tray_event_rx) = tokio::sync::mpsc::unbounded_channel::<TrayEvent>();
    let mut _tray_controller: Option<aura_core::tray::TrayController> = None;
    #[cfg(windows)]
    if options.tray_enabled {
        match aura_core::tray::claim_single_instance()? {
            aura_core::tray::ClaimOutcome::Primary(guard) => {
                _single_instance_guard = Some(guard);
            }
            aura_core::tray::ClaimOutcome::AlreadyRunning { version } => {
                info!(
                    running_version = %version,
                    "a newer aura instance is already running; exiting"
                );
                let _ = writeln!(
                    std::io::stderr(),
                    "aura {version} is already running; this build stands down"
                );
                return Ok(());
            }
            aura_core::tray::ClaimOutcome::ReplacedTimedOut => {
                warn!("the running instance did not release the single-instance lock in time; exiting");
                return Ok(());
            }
        }

        _tray_controller = Some(
            aura_core::tray::spawn(
                config_path.clone(),
                tray_event_tx.clone(),
                session_stats.clone(),
            )
            .await?,
        );
        info!("tray mode enabled");
    }

    // The out-of-process main window (Windows): the daemon listens on an
    // ephemeral localhost port and spawns `--ui-worker` copies of itself when
    // the user asks for the window, so the Slint runtime's memory leaves with
    // the window instead of staying with the tray daemon. When the server or
    // the worker fails, the window falls back to opening in-process.
    #[cfg(windows)]
    let ui_ipc: Option<aura_core::ipc::IpcEndpoint> = if options.tray_enabled {
        match aura_core::ipc::start_server(tray_event_tx.clone()).await {
            Ok(endpoint) => {
                // Let state persistence reach the resident window process.
                let _ = UI_ENDPOINT.set(endpoint.clone());
                Some(endpoint)
            }
            Err(error) => {
                warn!(error = %error, "ui-worker IPC server failed to start; windows will open in-process");
                None
            }
        }
    } else {
        None
    };
    #[cfg(windows)]
    let mut ui_worker_handle: Option<aura_core::ipc::WorkerHandle> = None;

    #[cfg(target_os = "macos")]
    {
        if options.tray_enabled {
            _tray_controller = Some(
                aura_core::tray::spawn(
                    config_path.clone(),
                    tray_event_tx.clone(),
                    session_stats.clone(),
                )
                .await?,
            );
            info!("macOS menu bar mode enabled");
        }
    }

    #[cfg(target_os = "linux")]
    {
        let session = linux_desktop::initialize(
            config_path.clone(),
            options.tray_enabled,
            tray_event_tx.clone(),
            session_stats.clone(),
        )
        .await?;
        if options.tray_enabled && session.desktop == linux_desktop::DesktopKind::Plasma {
            _tray_controller = Some(
                aura_core::tray::spawn(
                    config_path.clone(),
                    tray_event_tx.clone(),
                    session_stats.clone(),
                )
                .await?,
            );
            info!("Plasma StatusNotifierItem tray enabled");
        }
    }

    // Cache cleanup walks (and may delete files across) the whole cache. Keep
    // it off the startup path; the tray is already up by this point.
    {
        let cleanup_cache = cache.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = cleanup_cache.cleanup() {
                warn!(error = %error, "cache cleanup failed");
            }
        });
    }

    let backend = aura_core::wallpaper::default_backend();
    let mut last_image_id = persisted_state.last_image_id.clone();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mut initial_image_applied = false;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if config.renderer == RendererMode::Shader {
        match try_switch_once(
            &mut rotation,
            cache.as_ref(),
            &*backend,
            &config,
            SwitchMode::CachedOnly,
        )
        .await?
        {
            Some(next_id) => {
                session_stats.inc_images_shown();
                last_image_id = Some(next_id);
                initial_image_applied = true;
                persist_state(&state_store, &rotation, &favorites, last_image_id.clone())?;
                info!("prepared a persistent image fallback beneath the live shader");
            }
            None => {
                #[cfg(target_os = "macos")]
                return Err(anyhow::anyhow!(
                    "macOS shader mode requires at least one image for its crash-safe fallback"
                ));
                #[cfg(target_os = "linux")]
                warn!("no persistent image fallback was available beneath the Linux shader");
            }
        }
    }

    let mut renderer: Option<ShaderRenderer> = None;
    let mut renderer_event_rx: Option<tokio::sync::mpsc::UnboundedReceiver<RendererEvent>> = None;
    let mut active_mode = ActiveMode::Image;
    if config.renderer == RendererMode::Shader {
        if let Some(shader_config) = config.shader.clone() {
            let shader_name = shader_config.name.clone();
            match ShaderRenderer::start(shader_config) {
                Ok(mut shader_renderer) => {
                    renderer_event_rx = shader_renderer.take_event_receiver();
                    renderer = Some(shader_renderer);
                    active_mode = ActiveMode::Shader;
                    session_stats.set_shader_name(shader_name);
                    info!("shader renderer started");
                }
                Err(error) => {
                    warn!(
                        error = %error,
                        "shader renderer startup failed, falling back to image mode"
                    );
                }
            }
        } else {
            warn!("renderer is set to shader but shader config is missing, using image mode");
        }
    }
    session_stats.set_shader_active(active_mode == ActiveMode::Shader);
    if active_mode != ActiveMode::Shader {
        session_stats.set_shader_name(String::new());
    }

    // Windows applies the first wallpaper when the background refresh lands,
    // so the tray and the window can come up without waiting on the network.
    #[cfg(not(windows))]
    if active_mode == ActiveMode::Image && !initial_image_applied {
        if let Some(next_id) =
            try_switch_once(
                &mut rotation,
                cache.as_ref(),
                &*backend,
                &config,
                SwitchMode::CachedOnly,
            )
            .await?
        {
            session_stats.inc_images_shown();
            last_image_id = Some(next_id);
            persist_state(&state_store, &rotation, &favorites, last_image_id.clone())?;
        }
    }

    let mut scheduler = Scheduler::new(
        aura_core::state::minimum_switch_interval(config.image.timer),
        config.image.remote_update_timer,
    );
    // Last automatic switch per display, used to honour per-screen and
    // per-collection intervals on the scheduler's common base tick.
    let mut last_switch: HashMap<String, Instant> = HashMap::new();
    if updater_runtime.status() == UpdaterStatus::Idle {
        if launched_from_squirrel_firstrun {
            startup_update_check_deadline =
                Some(tokio::time::Instant::now() + Duration::from_secs(15));
            info!("delaying startup app update check because this is squirrel first run");
        } else if request_update_check(
            &updater_runtime,
            &mut updater_operation_in_progress,
            UpdateTrigger::Startup,
        ) {
            info!("startup app update check requested");
        }
    }
    info!("aura is running");

    loop {
        tokio::select! {
            background_refresh = async {
                if let Some(rx) = background_refresh_rx.as_mut() {
                    rx.recv().await
                } else {
                    std::future::pending::<Option<Result<Vec<ImageCandidate>>>>().await
                }
            } => {
                background_refresh_in_flight = false;
                match background_refresh {
                    Some(Ok(updated)) => {
                        let (next_local, next_remote) = count_images_by_origin(&updated);
                        local_images_count = next_local;
                        remote_images_count = next_remote;
                        session_stats.set_total_images(local_images_count + remote_images_count);
                        rotation.rebuild_pool(updated);
                        info!(pool_size = rotation.pool_size(), "background source refresh complete");
                        let mut switched = false;
                        if !startup_refresh_done {
                            startup_refresh_done = true;
                            rotation.restore_state(&persisted_state);
                            if active_mode == ActiveMode::Image {
                                match try_switch_once(
                                    &mut rotation,
                                    cache.as_ref(),
                                    &*backend,
                                    &config,
                                    SwitchMode::CachedOnly,
                                )
                                .await
                                {
                                    Ok(Some(next_id)) => {
                                        switched = true;
                                        session_stats.inc_images_shown();
                                        last_image_id = Some(next_id);
                                        if let Err(error) = persist_state(&state_store, &rotation, &favorites, last_image_id.clone()) {
                                            warn!(error = %error, "failed to persist state after the startup switch");
                                        }
                                    }
                                    Ok(None) => warn!("no wallpaper available after the startup source refresh"),
                                    Err(error) => warn!(error = %error, "startup wallpaper switch failed"),
                                }
                            }
                        }
                        if !switched {
                            spawn_remote_prefetch(
                                &rotation,
                                &cache,
                                config.image.format,
                                config.image.jpeg_quality,
                                0,
                            );
                        }
                    }
                    Some(Err(error)) => warn!(error = %error, "background source refresh failed"),
                    None => {}
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("ctrl-c received, stopping aura");
                stop_renderer(&mut renderer, "ctrl-c shutdown").await;
                persist_state(&state_store, &rotation, &favorites, last_image_id.clone())?;
                break;
            }
            _ = async {
                if let Some(deadline) = startup_update_check_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if startup_update_check_deadline.is_some() => {
                startup_update_check_deadline = None;
                if request_update_check(
                    &updater_runtime,
                    &mut updater_operation_in_progress,
                    UpdateTrigger::Startup,
                ) {
                    info!("delayed startup app update check requested");
                }
            }
            _ = async {
                if let Some(interval) = updater_interval.as_mut() {
                    interval.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if updater_interval.is_some() => {
                let _ = request_update_check(
                    &updater_runtime,
                    &mut updater_operation_in_progress,
                    UpdateTrigger::Periodic,
                );
            }
            updater_event = async {
                if let Some(receiver) = updater_event_rx.as_mut() {
                    receiver.recv().await
                } else {
                    std::future::pending::<Option<UpdaterEvent>>().await
                }
            }, if updater_event_rx.is_some() => {
                match updater_event {
                    Some(UpdaterEvent::Status(status)) => {
                        session_stats.set_app_update_status(status.label().to_string());
                        updater_operation_in_progress = updater_status_in_progress(status);
                    }
                    Some(UpdaterEvent::InstallReady) => {
                        restart_pending_on_next_switch = true;
                        if active_mode == ActiveMode::Shader
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &rotation,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(
                                &mut renderer,
                                "update restart while shader mode is active",
                            )
                            .await;
                            break;
                        }
                    }
                    None => {
                        updater_event_rx = None;
                        updater_operation_in_progress = false;
                        session_stats.set_app_update_status(UpdaterStatus::Unsupported.label().to_string());
                    }
                }
            }
            renderer_event = async {
                if let Some(receiver) = renderer_event_rx.as_mut() {
                    receiver.recv().await
                } else {
                    std::future::pending::<Option<RendererEvent>>().await
                }
            } => {
                if let Some(renderer_event) = renderer_event {
                    match renderer_event {
                        RendererEvent::Ready => info!("shader renderer ready"),
                        RendererEvent::Running => info!("shader renderer running"),
                        RendererEvent::Stopped => info!("shader renderer stopped"),
                        RendererEvent::Fatal { message } => {
                            warn!(error = %message, "shader renderer failed, switching to image mode");
                            stop_renderer(&mut renderer, "shader fatal fallback").await;
                            renderer = None;
                            renderer_event_rx = None;
                            active_mode = ActiveMode::Image;
                            session_stats.set_shader_active(false);
                            session_stats.set_shader_name(String::new());
                            match try_switch_once(
                                &mut rotation,
                                cache.as_ref(),
                                &*backend,
                                &config,
                                SwitchMode::CachedOnly,
                            )
                            .await
                            {
                                Ok(Some(next_id)) => {
                                    session_stats.inc_images_shown();
                                    last_image_id = Some(next_id);
                                    if let Err(error) = persist_state(&state_store, &rotation, &favorites, last_image_id.clone()) {
                                        warn!(error = %error, "failed to persist state after shader fallback");
                                    }
                                }
                                Ok(None) => {
                                    #[cfg(target_os = "linux")]
                                    return Err(anyhow::anyhow!(
                                        "Linux shell renderer failed and no image was available for desktop fallback"
                                    ));
                                    #[cfg(not(target_os = "linux"))]
                                    warn!("shader fallback requested image mode but no image was available");
                                }
                                Err(error) => {
                                    return Err(error).context(
                                        "shader renderer failed and the Linux/Windows image fallback could not be applied",
                                    );
                                }
                            }
                        }
                    }
                }
            }
            tray_event = tray_event_rx.recv() => {
                match tray_event {
                    Some(TrayEvent::NextWallpaper) => {
                        if active_mode != ActiveMode::Image {
                            warn!("Next Background ignored while shader mode is active");
                            continue;
                        }
                        // Switch FIRST, from the in-memory pool and the files
                        // the prefetch pump already put on disk: the user is
                        // watching the desktop, and a directory rescan must not
                        // sit between the click and the wallpaper. The rescan
                        // runs right afterwards, so the next switch still sees
                        // fresh files.
                        match try_switch_once(
                            &mut rotation,
                            cache.as_ref(),
                            &*backend,
                            &config,
                            SwitchMode::CachedOnly,
                        )
                        .await
                        {
                            Ok(Some(next_id)) => {
                                session_stats.inc_images_shown();
                                session_stats.inc_manual_skips();
                                last_image_id = Some(next_id);
                                if let Err(error) = persist_state(&state_store, &rotation, &favorites, last_image_id.clone()) {
                                    warn!(error = %error, "failed to persist state after tray wallpaper switch");
                                }
                            }
                            Ok(None) => warn!("tray requested switch but no image available"),
                            Err(error) => warn!(error = %error, "tray-requested wallpaper switch failed"),
                        }
                        // Refresh local sources AFTER the visible switch; this
                        // keeps the pool current for the next one without
                        // adding a directory walk to the click's latency.
                        match refresh_local_sources(&mut sources).await {
                            Ok(updated) => {
                                let (next_local_count, _) = count_images_by_origin(&updated);
                                local_images_count = next_local_count;
                                session_stats
                                    .set_total_images(local_images_count + remote_images_count);
                                let merged =
                                    merge_with_existing_remote_candidates(&rotation, updated);
                                rotation.rebuild_pool(merged);
                                info!(pool_size = rotation.pool_size(), "local refresh complete after tray switch");
                            }
                            Err(error) => warn!(error = %error, "local refresh failed after tray switch"),
                        }
                        if restart_pending_on_next_switch
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &rotation,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(&mut renderer, "restart after tray wallpaper switch").await;
                            break;
                        }
                    }
                    Some(TrayEvent::ReloadSettings) => {
                        info!("tray requested settings reload");

                        let loaded_config = match load_from_path_with_warnings(&config_path) {
                            Ok(loaded_config) => loaded_config,
                            Err(error) => {
                                warn!(error = %error, "failed to reload config; keeping current runtime settings");
                                continue;
                            }
                        };
                        log_config_warnings(&loaded_config.warnings);
                        let new_config = loaded_config.config;
                        // The HTTP client is rebuilt when the proxy value
                        // changes, so a proxy edited in the settings window
                        // takes effect without restarting the daemon.
                        aura_core::sources::rss::configure_client_proxy(new_config.proxy.clone());

                        let new_cache = match CacheManager::new(&new_config) {
                            Ok(new_cache) => Arc::new(new_cache),
                            Err(error) => {
                                warn!(error = %error, "failed to initialize cache from reloaded config; keeping current runtime settings");
                                continue;
                            }
                        };
                        {
                            let cleanup_cache = new_cache.clone();
                            tokio::task::spawn_blocking(move || {
                                if let Err(error) = cleanup_cache.cleanup() {
                                    warn!(error = %error, "cache cleanup failed after settings reload");
                                }
                            });
                        }

                        let mut new_sources = match build_sources(&new_config, new_cache.clone()) {
                            Ok(new_sources) => new_sources,
                            Err(error) => {
                                warn!(error = %error, "failed to build sources from reloaded config; keeping current runtime settings");
                                continue;
                            }
                        };

                        // Windows: a settings save must not freeze on the
                        // network. Refresh local sources now and let the full
                        // remote refresh land in the background like startup.
                        #[cfg(windows)]
                        let refreshed_candidates = match refresh_local_sources(&mut new_sources).await {
                            Ok(candidates) => candidates,
                            Err(error) => {
                                warn!(error = %error, "failed to refresh local sources after settings reload; keeping current runtime settings");
                                continue;
                            }
                        };
                        #[cfg(not(windows))]
                        let refreshed_candidates = match refresh_all_sources(&mut new_sources).await {
                            Ok(candidates) => candidates,
                            Err(error) => {
                                warn!(error = %error, "failed to refresh sources after settings reload; keeping current runtime settings");
                                continue;
                            }
                        };

                        let (next_local_count, next_remote_count) =
                            count_images_by_origin(&refreshed_candidates);
                        let mut preserved_state = rotation.export_state();
                        preserved_state.last_image_id = last_image_id.clone();
                        rotation.rebuild_pool(refreshed_candidates);
                        rotation.restore_state(&preserved_state);

                        let current_shader_config = config.shader.clone();
                        let renderer_action = determine_reload_renderer_action(
                            active_mode,
                            renderer.is_some(),
                            current_shader_config.as_ref(),
                            &new_config,
                        );

                        config = new_config;
                        cache = new_cache;
                        sources = new_sources;
                        #[cfg(windows)]
                        {
                            spawn_full_refresh_task(
                                &config,
                                &cache,
                                &background_refresh_tx,
                                &mut background_refresh_in_flight,
                            );
                        }
                        spawn_remote_prefetch(
                            &rotation,
                            &cache,
                            config.image.format,
                            config.image.jpeg_quality,
                            0,
                        );
                        state_store = StateStore::new(config.state_file.clone());
                        scheduler =
                            Scheduler::new(
                                aura_core::state::minimum_switch_interval(config.image.timer),
                                config.image.remote_update_timer,
                            );
                        local_images_count = next_local_count;
                        remote_images_count = next_remote_count;
                        session_stats.set_total_images(local_images_count + remote_images_count);
                        session_stats.set_timer_display(format_config_duration(config.image.timer));
                        session_stats.set_remote_update_timer_display(format_config_duration(
                            config.image.remote_update_timer,
                        ));
                        aura_core::logging::set_level(&config.log_level);

                        updater_runtime = aura_core::updater::initialize(&config.updater, relaunch_args.clone());
                        updater_event_rx = updater_runtime.take_event_receiver();
                        updater_restart_context = updater_runtime.restart_context();
                        updater_operation_in_progress = false;
                        startup_update_check_deadline = None;
                        updater_interval = updater_runtime.check_interval().map(|check_interval| {
                            let mut interval = tokio::time::interval_at(
                                tokio::time::Instant::now() + check_interval,
                                check_interval,
                            );
                            interval
                                .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                            interval
                        });
                        session_stats
                            .set_app_update_status(updater_runtime.status().label().to_string());
                        if updater_runtime.status() == UpdaterStatus::Idle {
                            let _ = request_update_check(
                                &updater_runtime,
                                &mut updater_operation_in_progress,
                                UpdateTrigger::Startup,
                            );
                        }

                        match renderer_action {
                            ReloadRendererAction::KeepImageMode => {
                                session_stats.set_shader_active(false);
                                session_stats.set_shader_name(String::new());
                            }
                            ReloadRendererAction::KeepCurrentShader => {
                                if config.shader.is_none() {
                                    config.shader = current_shader_config.clone();
                                    warn!("reloaded config omitted shader settings while shader mode is active; keeping current shader runtime");
                                }
                                session_stats.set_shader_active(true);
                                session_stats.set_shader_name(
                                    config
                                        .shader
                                        .as_ref()
                                        .map(|shader| shader.name.clone())
                                        .unwrap_or_default(),
                                );
                                info!("settings reload left live shader configuration unchanged");
                            }
                            ReloadRendererAction::StopShader => {
                                stop_renderer(&mut renderer, "settings reload switched runtime to image mode").await;
                                renderer = None;
                                renderer_event_rx = None;
                                active_mode = ActiveMode::Image;
                                session_stats.set_shader_active(false);
                                session_stats.set_shader_name(String::new());
                                info!("settings reload switched runtime to image mode");
                            }
                            ReloadRendererAction::StartShader(shader_config) => {
                                stop_renderer(&mut renderer, "settings reload restarting shader mode").await;
                                renderer = None;
                                renderer_event_rx = None;
                                active_mode = ActiveMode::Image;
                                session_stats.set_shader_active(false);
                                session_stats.set_shader_name(String::new());

                                let shader_name = shader_config.name.clone();
                                match ShaderRenderer::start(shader_config) {
                                    Ok(mut new_renderer) => {
                                        renderer_event_rx = new_renderer.take_event_receiver();
                                        renderer = Some(new_renderer);
                                        active_mode = ActiveMode::Shader;
                                        session_stats.set_shader_active(true);
                                        session_stats.set_shader_name(shader_name);
                                        info!("settings reload switched runtime to shader mode");
                                    }
                                    Err(error) => {
                                        warn!(error = %error, "failed to start shader mode from reloaded settings");
                                    }
                                }
                            }
                            ReloadRendererAction::ApplyShaderConfig(shader_config) => {
                                let shader_name = shader_config.name.clone();
                                match renderer.as_ref() {
                                    Some(renderer) => match renderer.apply_config(shader_config).await {
                                        Ok(()) => {
                                            active_mode = ActiveMode::Shader;
                                            session_stats.set_shader_active(true);
                                            session_stats.set_shader_name(shader_name);
                                            info!("settings reload updated live shader configuration");
                                        }
                                        Err(error) => {
                                            config.shader = current_shader_config.clone();
                                            session_stats.set_shader_active(true);
                                            session_stats.set_shader_name(
                                                current_shader_config
                                                    .as_ref()
                                                    .map(|shader| shader.name.clone())
                                                    .unwrap_or_default(),
                                            );
                                            warn!(error = %error, "failed to apply reloaded shader settings; keeping current shader runtime");
                                        }
                                    },
                                    None => {
                                        warn!("shader reload requested a live config update but no renderer was active; attempting a fresh shader start");
                                        if let Some(shader_config) = config.shader.clone() {
                                            let shader_name = shader_config.name.clone();
                                            match ShaderRenderer::start(shader_config) {
                                                Ok(mut new_renderer) => {
                                                    renderer_event_rx = new_renderer.take_event_receiver();
                                                    renderer = Some(new_renderer);
                                                    active_mode = ActiveMode::Shader;
                                                    session_stats.set_shader_active(true);
                                                    session_stats.set_shader_name(shader_name);
                                                    info!("settings reload recovered shader mode with a fresh renderer start");
                                                }
                                                Err(error) => {
                                                    active_mode = ActiveMode::Image;
                                                    session_stats.set_shader_active(false);
                                                    session_stats.set_shader_name(String::new());
                                                    warn!(error = %error, "failed to recover shader mode after missing renderer during settings reload");
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        if active_mode == ActiveMode::Image {
                            match try_switch_once(
                                &mut rotation,
                                cache.as_ref(),
                                &*backend,
                                &config,
                                SwitchMode::CachedOnly,
                            )
                            .await
                            {
                                Ok(Some(next_id)) => {
                                    session_stats.inc_images_shown();
                                    last_image_id = Some(next_id);
                                }
                                Ok(None) => warn!("settings reload kept image mode but no image was available"),
                                Err(error) => warn!(error = %error, "failed to apply wallpaper after settings reload"),
                            }
                        }

                        if restart_pending_on_next_switch
                            && active_mode == ActiveMode::Shader
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &rotation,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(&mut renderer, "restart after settings reload").await;
                            break;
                        }

                        if let Err(error) =
                            persist_state(&state_store, &rotation, &favorites, last_image_id.clone())
                        {
                            warn!(error = %error, "failed to persist state after settings reload");
                        }
                        info!("settings reload complete");
                    }
                    Some(TrayEvent::CheckForUpdates) => {
                        let _ = request_update_check(
                            &updater_runtime,
                            &mut updater_operation_in_progress,
                            UpdateTrigger::Manual,
                        );
                    }
                    Some(TrayEvent::OpenSettings) => {
                        #[cfg(windows)]
                        open_main_window(
                            &mut ui_worker_handle,
                            ui_ipc.as_ref(),
                            &config_path,
                            1,
                        );
                        #[cfg(not(windows))]
                        if let Err(error) = aura_core::tray::open_settings(&config_path) {
                            warn!(error = %error, path = %config_path.display(), "failed to open settings");
                        }
                    }
                    Some(TrayEvent::OpenWallpaperPicker) => {
                        #[cfg(windows)]
                        open_main_window(
                            &mut ui_worker_handle,
                            ui_ipc.as_ref(),
                            &config_path,
                            0,
                        );
                        #[cfg(not(windows))]
                        if let Err(error) = aura_core::tray::open_settings(&config_path) {
                            warn!(error = %error, path = %config_path.display(), "failed to open settings");
                        }
                    }
                    Some(TrayEvent::ApplyWallpaper(path)) => {
                        if active_mode != ActiveMode::Image {
                            warn!("picked wallpaper ignored while shader mode is active");
                            continue;
                        }
                        if !path.is_file() {
                            warn!(path = %path.display(), "picked wallpaper no longer exists");
                            continue;
                        }
                        match backend.set_wallpapers(&[path.as_path()]) {
                            Ok(()) => {
                                info!(path = %path.display(), "picked wallpaper applied to all displays");
                                aura_core::state::record_wallpaper_use(&path);
                                // Every display saw this manual switch, so every
                                // display's collection memory records it and keeps
                                // following what the user set on it.
                                let collection =
                                    aura_core::monitor_collections::collection_id_for_path(
                                        &path,
                                        &config.image.sources,
                                    );
                                for (key, name) in aura_core::wallpaper::monitor_identities_for(&*backend) {
                                    aura_core::state::record_monitor_apply(
                                        &key,
                                        &name,
                                        &path.to_string_lossy(),
                                        Some(collection.clone()),
                                    );
                                }
                                session_stats.inc_images_shown();
                                last_image_id = Some(path.to_string_lossy().into_owned());
                                if let Err(error) =
                                    persist_state(&state_store, &rotation, &favorites, last_image_id.clone())
                                {
                                    warn!(error = %error, "failed to persist state after picked wallpaper");
                                }
                            }
                            Err(error) => warn!(
                                error = %error,
                                path = %path.display(),
                                "failed to apply picked wallpaper"
                            ),
                        }
                    }
                    Some(TrayEvent::ApplyWallpaperToMonitor(path, monitor_key)) => {
                        if active_mode != ActiveMode::Image {
                            warn!("picked wallpaper ignored while shader mode is active");
                            if let Some(ipc) = ui_ipc.as_ref() {
                                ipc.send_status("应用失败：着色器模式下不能设置壁纸");
                            }
                            continue;
                        }
                        if !path.is_file() {
                            warn!(path = %path.display(), "picked wallpaper no longer exists");
                            if let Some(ipc) = ui_ipc.as_ref() {
                                ipc.send_status(&format!("应用失败：文件不存在 {}", path.display()));
                            }
                            continue;
                        }
                        // The picker addressed the display by its stable device
                        // path; translate it back into the backend's own
                        // enumeration index for the per-monitor COM call.
                        let mut identities = aura_core::wallpaper::monitor_identities_for(&*backend);
                        let monitor_index = identities
                            .iter()
                            .position(|(key, _)| *key == monitor_key);
                        let Some(monitor_index) = monitor_index else {
                            warn!(
                                monitor = %monitor_key,
                                "display to apply on is no longer present"
                            );
                            if let Some(ipc) = ui_ipc.as_ref() {
                                ipc.send_status(&format!(
                                    "应用失败：找不到屏幕 {monitor_key}（可能已断开）"
                                ));
                            }
                            continue;
                        };
                        let target_name = identities[monitor_index].1.clone();
                        if let Some(ipc) = ui_ipc.as_ref() {
                            ipc.send_status(&format!("正在应用壁纸到 {target_name}…"));
                        }
                        match backend.set_wallpaper_for_monitor(path.as_path(), monitor_index) {
                            Ok(()) => {
                                info!(
                                    path = %path.display(),
                                    monitor = monitor_index,
                                    "picked wallpaper applied to display"
                                );
                                aura_core::state::record_wallpaper_use(&path);
                                // This display's manual switch: remember the image
                                // and the collection it came from, so rotation on
                                // this display prefers that collection from now on.
                                let (key, name) = identities
                                    .remove(monitor_index);
                                let collection =
                                    aura_core::monitor_collections::collection_id_for_path(
                                        &path,
                                        &config.image.sources,
                                    );
                                aura_core::state::record_monitor_apply(
                                    &key,
                                    &name,
                                    &path.to_string_lossy(),
                                    Some(collection),
                                );
                                last_image_id = Some(path.to_string_lossy().into_owned());
                                if let Err(error) =
                                    persist_state(&state_store, &rotation, &favorites, last_image_id.clone())
                                {
                                    warn!(error = %error, "failed to persist state after per-monitor wallpaper");
                                }
                                if let Some(ipc) = ui_ipc.as_ref() {
                                    ipc.send_status(&format!("已应用到 {target_name}：{}", path.display()));
                                }
                            }
                            Err(error) => {
                                warn!(
                                    error = %error,
                                    path = %path.display(),
                                    monitor = monitor_index,
                                    "failed to apply picked wallpaper to display"
                                );
                                if let Some(ipc) = ui_ipc.as_ref() {
                                    ipc.send_status(&format!("应用失败：{target_name} - {error:#}"));
                                }
                            }
                        }
                    }
                    Some(TrayEvent::AddFavorite(path)) => {
                        let key = path.to_string_lossy().into_owned();
                        let toggled_on = if favorites.contains(&key) {
                            favorites.retain(|existing| existing != &key);
                            false
                        } else {
                            favorites.push(key);
                            true
                        };
                        if let Err(error) =
                            persist_state(&state_store, &rotation, &favorites, last_image_id.clone())
                        {
                            warn!(error = %error, "failed to persist favorites");
                        }
                        info!(count = favorites.len(), toggled_on, "wallpaper favorite toggled");
                    }
                    Some(TrayEvent::RemoveWallpaper(path)) => {
                        let removed_from_pool = rotation.remove_by_path(&path);
                        let path_key = path.to_string_lossy().to_string();
                        favorites.retain(|entry| entry != &path_key);
                        // Remember what the user removed, otherwise the next
                        // source refresh re-discovers the URL and the prefetch
                        // pump downloads the file straight back. A preview row
                        // is only known by its image URL (no cache file yet), so
                        // block the cache key that URL would be saved under.
                        let is_remote = path_key.starts_with("http://")
                            || path_key.starts_with("https://");
                        let blocked = if is_remote {
                            let key = aura_core::sources::rss::hash_image_url(&path_key);
                            aura_core::state::block_cache_key(&key);
                            Some(key)
                        } else {
                            aura_core::state::cache_key_of(&path).map(|key| {
                                aura_core::state::block_cache_key(&key);
                                key
                            })
                        };

                        // Older builds recorded the processed copy (e.g.
                        // cache\processed\*.jpg) as the display's current
                        // wallpaper instead of the source file. Name it before
                        // the source disappears so deleting that card can still
                        // recognize the displays showing it; otherwise the
                        // delete would silently leave the image on screen.
                        let converted_current = if path.exists() {
                            match aura_core::image_pipeline::processed_copy_of(
                                &path,
                                cache.as_ref(),
                                config.image.format,
                                config.image.jpeg_quality,
                            ) {
                                Ok(converted) => converted,
                                Err(error) => {
                                    warn!(
                                        error = %error,
                                        path = %path.display(),
                                        "failed to compute the processed copy of a deleted wallpaper"
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        let converted_key = converted_current
                            .as_ref()
                            .map(|converted| converted.to_string_lossy().into_owned());

                        let mut deleted_file = false;
                        if path.exists() {
                            match std::fs::remove_file(&path) {
                                Ok(()) => deleted_file = true,
                                Err(error) => warn!(
                                    error = %error,
                                    path = %path.display(),
                                    "failed to delete wallpaper file"
                                ),
                            }
                        }
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after wallpaper removal");
                        }
                        info!(
                            path = %path.display(),
                            removed_from_pool,
                            deleted_file,
                            blocked_key = blocked.as_deref().unwrap_or("none"),
                            blocked_total = aura_core::state::block_snapshot().len(),
                            "wallpaper removed from picker"
                        );

                        // Deleting the wallpaper that is currently on screen
                        // would leave that display pointing at a file that no
                        // longer exists (Windows keeps showing the cached copy
                        // until something replaces it). Put a fresh wallpaper
                        // on exactly the displays that were showing the removed
                        // one; other displays keep what they have.
                        if active_mode == ActiveMode::Image {
                            let profiles = aura_core::state::monitor_profiles_snapshot();
                            let shows_removed = |profile: &aura_core::state::MonitorProfile| {
                                profile_shows_wallpaper(
                                    profile,
                                    &path_key,
                                    converted_key.as_deref(),
                                )
                            };
                            let monitor_keys = aura_core::wallpaper::monitor_keys_for(&*backend);
                            let due: HashSet<usize> = monitor_keys
                                .iter()
                                .enumerate()
                                .filter(|(_, key)| {
                                    profiles
                                        .iter()
                                        .any(|profile| profile.monitor_key == **key && shows_removed(profile))
                                })
                                .map(|(index, _)| index)
                                .collect();
                            if !due.is_empty() {
                                let mut switched = switch_pass_targets(
                                    &mut rotation,
                                    cache.as_ref(),
                                    &*backend,
                                    &config,
                                    SwitchMode::CachedOnly,
                                    Some(&due),
                                )
                                .await;
                                if matches!(switched, Ok(None)) {
                                    switched = switch_pass_targets(
                                        &mut rotation,
                                        cache.as_ref(),
                                        &*backend,
                                        &config,
                                        SwitchMode::AllowDownload,
                                        Some(&due),
                                    )
                                    .await;
                                }
                                match switched {
                                    Ok(Some(next_id)) => {
                                        session_stats.inc_images_shown();
                                        last_image_id = Some(next_id);
                                        if let Err(error) = persist_state(
                                            &state_store,
                                            &rotation,
                                            &favorites,
                                            last_image_id.clone(),
                                        ) {
                                            warn!(error = %error, "failed to persist state after replacing a deleted wallpaper");
                                        }
                                        info!("replaced the deleted wallpaper on its displays");
                                    }
                                    Ok(None) => warn!(
                                        "deleted the current wallpaper but no replacement image was available"
                                    ),
                                    Err(error) => warn!(
                                        error = %error,
                                        "failed to replace the deleted wallpaper"
                                    ),
                                }
                            }
                        }
                    }
                    Some(TrayEvent::ClearBlocklist) => {
                        let cleared = aura_core::state::clear_blocklist();
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after clearing the blocklist");
                        }
                        info!(
                            cleared,
                            "wallpaper blocklist cleared; those images return on the next source refresh"
                        );
                    }
                    Some(TrayEvent::ForgetMonitorCollections(monitor_key)) => {
                        let unbound = aura_core::state::forget_monitor_collections(&monitor_key);
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after unbinding a display's collections");
                        }
                        info!(
                            monitor = %monitor_key,
                            unbound,
                            "display stopped following its collections; rotation falls back to the shared pool"
                        );
                    }
                    Some(TrayEvent::SetMonitorCollections(monitor_key, collections)) => {
                        let name = aura_core::wallpaper::monitor_identities_for(&*backend)
                            .into_iter()
                            .find(|(key, _)| *key == monitor_key)
                            .map(|(_, name)| name)
                            .unwrap_or_else(|| monitor_key.clone());
                        aura_core::state::set_monitor_collections(
                            &monitor_key,
                            &name,
                            collections.clone(),
                        );
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist display collection bindings");
                        }
                        if let Some(ipc) = ui_ipc.as_ref() {
                            ipc.send_status(&format!(
                                "{} 已绑定 {} 个收藏合集",
                                name,
                                collections.len()
                            ));
                        }
                    }
                    Some(TrayEvent::SetMonitorColor(monitor_key, color)) => {
                        let name = aura_core::wallpaper::monitor_identities_for(&*backend)
                            .into_iter()
                            .find(|(key, _)| *key == monitor_key)
                            .map(|(_, name)| name)
                            .unwrap_or_else(|| monitor_key.clone());
                        aura_core::state::set_monitor_color(&monitor_key, &name, color.clone());
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist display colour");
                        }
                        if let Some(ipc) = ui_ipc.as_ref() {
                            ipc.send_status(&format!("{name} 标识色已更新"));
                        }
                    }
                    Some(TrayEvent::SetMonitorInterval(monitor_key, secs)) => {
                        let name = aura_core::wallpaper::monitor_identities_for(&*backend)
                            .into_iter()
                            .find(|(key, _)| *key == monitor_key)
                            .map(|(_, name)| name)
                            .unwrap_or_else(|| monitor_key.clone());
                        aura_core::state::set_monitor_interval(&monitor_key, &name, secs);
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist display interval");
                        }
                        match secs {
                            Some(secs) => {
                                scheduler.replace(
                                    aura_core::state::minimum_switch_interval(config.image.timer),
                                    config.image.remote_update_timer,
                                );
                                if let Some(ipc) = ui_ipc.as_ref() {
                                    ipc.send_status(&format!("{name} 轮换间隔设为 {secs} 秒"));
                                }
                            }
                            None => {
                                if let Some(ipc) = ui_ipc.as_ref() {
                                    ipc.send_status(&format!("{name} 轮换间隔恢复跟随合集/全局"));
                                }
                            }
                        }
                    }
                    Some(TrayEvent::SetCollectionPref {
                        id,
                        label,
                        interval_secs,
                        sort_index,
                    }) => {
                        aura_core::state::set_collection_pref(aura_core::state::CollectionPref {
                            id: id.clone(),
                            label,
                            interval_secs,
                            sort_index,
                        });
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist collection preferences");
                        }
                        scheduler.replace(
                            aura_core::state::minimum_switch_interval(config.image.timer),
                            config.image.remote_update_timer,
                        );
                        if let Some(ipc) = ui_ipc.as_ref() {
                            ipc.send_status(&format!("收藏合集 {id} 的设置已保存"));
                        }
                    }
                    Some(TrayEvent::SetActiveCollections(collections)) => {
                        aura_core::state::load_active_collections(&collections);
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist active collections");
                        }
                        if let Some(ipc) = ui_ipc.as_ref() {
                            ipc.send_status(&format!(
                                "展示 {} 个收藏合集（空 = 全部）",
                                collections.len()
                            ));
                        }
                    }
                    Some(TrayEvent::SetCollectionSort(index)) => {
                        aura_core::state::load_collection_sort_index(index);
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist collection sort");
                        }
                    }
                    Some(TrayEvent::ClearMonitorHistory(monitor_key)) => {
                        let cleared = aura_core::state::clear_monitor_history(&monitor_key);
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after clearing a display's history");
                        }
                        info!(
                            monitor = %monitor_key,
                            cleared,
                            "display switch history cleared"
                        );
                    }
                    Some(TrayEvent::ReorderMonitors(order)) => {
                        aura_core::state::load_monitor_order(&order);
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after reordering displays");
                        }
                        info!(
                            order = %order.join(" > "),
                            "display order updated; chips, per-monitor apply and rotation follow it"
                        );
                    }
                    Some(TrayEvent::ReorderWallpapers(order)) => {
                        aura_core::state::load_wallpaper_order(&order);
                        if let Err(error) = persist_state(
                            &state_store,
                            &rotation,
                            &favorites,
                            last_image_id.clone(),
                        ) {
                            warn!(error = %error, "failed to persist state after reordering wallpapers");
                        }
                        info!(
                            count = order.len(),
                            "wallpaper order updated; the picker's dragged order is kept across opens"
                        );
                    }
                    Some(TrayEvent::Exit) => {
                        info!("tray requested exit, stopping aura");
                        stop_renderer(&mut renderer, "tray exit").await;
                        persist_state(&state_store, &rotation, &favorites, last_image_id.clone())?;
                        break;
                    }
                    None => {
                        info!("tray event channel closed, stopping aura");
                        stop_renderer(&mut renderer, "tray event channel closed").await;
                        persist_state(&state_store, &rotation, &favorites, last_image_id.clone())?;
                        break;
                    }
                }
            }
            event = scheduler.next_event() => {
                match event {
                    SchedulerEvent::SwitchImage => {
                        if active_mode != ActiveMode::Image {
                            continue;
                        }
                        match refresh_local_sources(&mut sources).await {
                            Ok(updated) => {
                                let (next_local_count, _) = count_images_by_origin(&updated);
                                local_images_count = next_local_count;
                                session_stats
                                    .set_total_images(local_images_count + remote_images_count);
                                let merged =
                                    merge_with_existing_remote_candidates(&rotation, updated);
                                rotation.rebuild_pool(merged);
                                info!(pool_size = rotation.pool_size(), "local refresh complete before timer switch");
                            }
                            Err(error) => warn!(error = %error, "local refresh failed before timer switch"),
                        }
                        // Only the displays whose own (or their collections')
                        // interval elapsed take part in this tick.
                        let identities = wallpaper::monitor_identities_for(&*backend);
                        let due_indices: HashSet<usize> = identities
                            .iter()
                            .enumerate()
                            .filter(|(_, (key, _))| {
                                let interval = aura_core::state::effective_monitor_interval(
                                    key,
                                    config.image.timer,
                                );
                                last_switch
                                    .get(key)
                                    .is_none_or(|when| when.elapsed() >= interval)
                            })
                            .map(|(index, _)| index)
                            .collect();
                        if !due_indices.is_empty() {
                            match switch_pass_targets(
                                &mut rotation,
                                cache.as_ref(),
                                &*backend,
                                &config,
                                SwitchMode::CachedOnly,
                                Some(&due_indices),
                            )
                            .await
                            {
                                Ok(Some(next_id)) => {
                                    let switched_at = Instant::now();
                                    for (index, (key, _)) in identities.iter().enumerate() {
                                        if due_indices.contains(&index) {
                                            last_switch.insert(key.clone(), switched_at);
                                        }
                                    }
                                    session_stats.inc_images_shown();
                                    last_image_id = Some(next_id);
                                    if let Err(error) = persist_state(&state_store, &rotation, &favorites, last_image_id.clone()) {
                                        warn!(error = %error, "failed to persist state after wallpaper switch");
                                    }
                                }
                                Ok(None) => {
                                    warn!("no image available for switch");
                                }
                                Err(error) => {
                                    warn!(error = %error, "failed to switch wallpaper");
                                }
                            }
                        }
                        if restart_pending_on_next_switch
                            && restart_after_update(
                                updater_restart_context.as_ref(),
                                &state_store,
                                &rotation,
                                &favorites,
                                last_image_id.clone(),
                                &mut _single_instance_guard,
                            )
                        {
                            stop_renderer(&mut renderer, "restart after scheduled wallpaper switch").await;
                            break;
                        }
                    }
                    SchedulerEvent::RefreshRemote => {
                        #[cfg(windows)]
                        {
                            spawn_full_refresh_task(
                                &config,
                                &cache,
                                &background_refresh_tx,
                                &mut background_refresh_in_flight,
                            );
                        }
                        #[cfg(not(windows))]
                        match refresh_all_sources(&mut sources).await {
                            Ok(updated) => {
                                let (next_local_count, next_remote_count) =
                                    count_images_by_origin(&updated);
                                local_images_count = next_local_count;
                                remote_images_count = next_remote_count;
                                session_stats
                                    .set_total_images(local_images_count + remote_images_count);
                                rotation.rebuild_pool(updated);
                                info!(pool_size = rotation.pool_size(), "full refresh complete");
                                spawn_remote_prefetch(
                                    &rotation,
                                    &cache,
                                    config.image.format,
                                    config.image.jpeg_quality,
                                    0,
                                );
                            }
                            Err(error) => warn!(error = %error, "source refresh failed"),
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

async fn stop_renderer(renderer: &mut Option<ShaderRenderer>, action: &str) {
    if let Some(renderer) = renderer.as_mut() {
        if let Err(error) = renderer.stop_async().await {
            warn!(error = %error, action, "failed to stop shader renderer");
        }
    }
}

fn determine_reload_renderer_action(
    active_mode: ActiveMode,
    has_renderer: bool,
    current_shader_config: Option<&ShaderConfig>,
    new_config: &aura_core::config::AuraConfig,
) -> ReloadRendererAction {
    match new_config.renderer {
        RendererMode::Image => {
            if active_mode == ActiveMode::Shader && has_renderer {
                ReloadRendererAction::StopShader
            } else {
                ReloadRendererAction::KeepImageMode
            }
        }
        RendererMode::Shader => {
            let Some(shader_config) = new_config.shader.clone() else {
                return if active_mode == ActiveMode::Shader && has_renderer {
                    ReloadRendererAction::KeepCurrentShader
                } else {
                    ReloadRendererAction::KeepImageMode
                };
            };

            if active_mode == ActiveMode::Shader && has_renderer {
                if current_shader_config == Some(&shader_config) {
                    ReloadRendererAction::KeepCurrentShader
                } else {
                    ReloadRendererAction::ApplyShaderConfig(shader_config)
                }
            } else {
                ReloadRendererAction::StartShader(shader_config)
            }
        }
    }
}

fn log_config_warnings(warnings: &[ConfigWarning]) {
    for warning in warnings {
        if let Some(raw_value) = warning.raw_value.as_deref() {
            warn!(
                config_key = %warning.key_path,
                issue = %warning.issue,
                fallback = %warning.fallback,
                raw_value = %raw_value,
                "config warning"
            );
        } else {
            warn!(
                config_key = %warning.key_path,
                issue = %warning.issue,
                fallback = %warning.fallback,
                "config warning"
            );
        }
    }
}

fn write_startup_stage(debug_requested: bool, stage: &str) {
    if !debug_requested {
        return;
    }
    let _ = writeln!(std::io::stderr(), "stage: {stage}");
    let _ = std::io::stderr().flush();
}

fn request_update_check(
    updater_runtime: &aura_core::updater::UpdaterRuntime,
    updater_operation_in_progress: &mut bool,
    trigger: UpdateTrigger,
) -> bool {
    if *updater_operation_in_progress {
        return false;
    }
    if updater_runtime.request_check(trigger) {
        *updater_operation_in_progress = true;
        return true;
    }
    false
}

fn updater_status_in_progress(status: UpdaterStatus) -> bool {
    matches!(
        status,
        UpdaterStatus::Checking
            | UpdaterStatus::UpdateAvailable
            | UpdaterStatus::Installing
            | UpdaterStatus::InstalledPendingRestart
    )
}

fn restart_after_update(
    restart_context: Option<&RestartContext>,
    state_store: &StateStore,
    rotation: &RotationManager,
    favorites: &[String],
    last_image_id: Option<String>,
    single_instance_guard: &mut Option<aura_core::tray::SingleInstanceGuard>,
) -> bool {
    let Some(restart_context) = restart_context else {
        warn!("unable to restart after update: restart context is unavailable");
        return false;
    };
    if let Err(error) = persist_state(state_store, rotation, &favorites, last_image_id) {
        warn!(error = %error, "failed to persist state before update restart");
        return false;
    }

    let released_tray_guard = single_instance_guard.take();
    if released_tray_guard.is_some() {
        info!("released tray single-instance guard before relaunch");
    }

    if let Err(error) = aura_core::updater::restart_installed_app(restart_context) {
        warn!(error = %error, "failed to relaunch app after update install");
        if released_tray_guard.is_some() {
            match aura_core::tray::try_acquire_single_instance() {
                Ok(Some(guard)) => {
                    *single_instance_guard = Some(guard);
                    warn!("reacquired tray single-instance guard after relaunch failure");
                }
                Ok(None) => {
                    warn!("failed to reacquire tray single-instance guard after relaunch failure: guard is already held");
                }
                Err(error) => {
                    warn!(error = %error, "failed to reacquire tray single-instance guard after relaunch failure");
                }
            }
        }
        return false;
    }

    info!("relaunch command succeeded; exiting current process for update handoff");
    true
}

fn print_version_banner() {
    let info = aura_core::version::get_version();
    println!("{}", info.full_version_number(true));
}

#[cfg(windows)]
fn ensure_debug_console(options: &CliOptions) -> Result<()> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Console::AllocConsole;

    if !options.debug_terminal && !options.print_version {
        return Ok(());
    }

    if unsafe { AllocConsole() } != 0 {
        return Ok(());
    }

    let alloc_error = unsafe { GetLastError() };
    if alloc_error == ERROR_ACCESS_DENIED {
        return Ok(());
    }

    anyhow::bail!("failed to initialize debug console (alloc_error={alloc_error})");
}

#[cfg(not(windows))]
fn ensure_debug_console(_: &CliOptions) -> Result<()> {
    Ok(())
}

async fn refresh_all_sources(sources: &mut [Box<dyn ImageSource>]) -> Result<Vec<ImageCandidate>> {
    refresh_sources_filtered(sources, |_| true, "full").await
}

/// Kick a full source refresh onto a background task (Windows). The caller
/// keeps running so the tray and the event loop stay responsive while the RSS
/// and Wallhaven requests are in flight. Results arrive on the channel
/// selected by the daemon loop.
#[cfg(windows)]
fn spawn_full_refresh_task(
    config: &aura_core::config::AuraConfig,
    cache: &Arc<CacheManager>,
    tx: &UnboundedSender<Result<Vec<ImageCandidate>>>,
    in_flight: &mut bool,
) -> bool {
    if *in_flight {
        info!("a source refresh is already running; skipping duplicate request");
        return false;
    }
    let mut refresh_sources = match build_sources(config, cache.clone()) {
        Ok(refresh_sources) => refresh_sources,
        Err(error) => {
            warn!(error = %error, "failed to build sources for a background refresh");
            return false;
        }
    };
    *in_flight = true;
    let tx = tx.clone();
    tokio::spawn(async move {
        let result = refresh_all_sources(&mut refresh_sources).await;
        let _ = tx.send(result);
    });
    true
}

async fn refresh_local_sources(
    sources: &mut [Box<dyn ImageSource>],
) -> Result<Vec<ImageCandidate>> {
    refresh_sources_filtered(
        sources,
        |kind| matches!(kind, SourceKind::File | SourceKind::Directory),
        "local",
    )
    .await
}

async fn refresh_sources_filtered<F>(
    sources: &mut [Box<dyn ImageSource>],
    mut should_refresh: F,
    scope: &str,
) -> Result<Vec<ImageCandidate>>
where
    F: FnMut(SourceKind) -> bool,
{
    let mut candidates = Vec::new();
    let mut unique = HashSet::new();
    let blocked: HashSet<String> = aura_core::state::BLOCKLIST
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();

    for source in sources.iter_mut() {
        if !should_refresh(source.kind()) {
            continue;
        }

        match source.refresh().await {
            Ok(items) => {
                info!(
                    scope = scope,
                    source = source.name(),
                    count = items.len(),
                    "source refresh"
                );
                for item in items {
                    if unique.insert(item.id.clone()) {
                        candidates.push(item);
                    }
                }
            }
            Err(error) => {
                warn!(source = source.name(), error = %error, "source refresh failed");
            }
        }
    }

    let blocked_count = aura_core::sources::filter_blocked(&mut candidates, &blocked);
    if blocked_count > 0 {
        info!(
            scope = scope,
            skipped = blocked_count,
            "skipped wallpapers the user deleted from the picker"
        );
    }

    candidates.sort_by(|a, b| {
        let a_key = a
            .mtime
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let b_key = b
            .mtime
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        b_key
            .cmp(&a_key)
            .then_with(|| a.sort_key().cmp(b.sort_key()))
    });

    info!(scope = scope, count = candidates.len(), "merged candidates");
    Ok(candidates)
}

/// Where a switch is allowed to get its wallpaper from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwitchMode {
    /// Only wallpapers whose file is already on disk (local source, or remote
    /// image already sitting in the download cache). Never touches the
    /// network, so a click stays instant. Candidates that are not on disk yet
    /// are put back in the queue for a later pass.
    CachedOnly,
    /// Download whatever is needed. Only used where waiting is expected
    /// (first startup with an empty cache, picker "apply") or as the last
    /// resort when the cache holds nothing at all.
    AllowDownload,
}

async fn try_switch_once(
    rotation: &mut RotationManager,
    cache: &CacheManager,
    backend: &dyn aura_core::wallpaper::WallpaperBackend,
    config: &aura_core::config::AuraConfig,
    mode: SwitchMode,
) -> Result<Option<String>> {
    if let Some(id) = switch_pass(rotation, cache, backend, config, mode).await? {
        return Ok(Some(id));
    }

    // Nothing usable locally: rather than leaving the wallpaper untouched we
    // fall back to a download for this one switch. The background prefetch
    // pump normally keeps this branch cold.
    if mode == SwitchMode::CachedOnly {
        warn!("no cached wallpaper available for an instant switch, falling back to a download");
        return switch_pass(rotation, cache, backend, config, SwitchMode::AllowDownload).await;
    }

    Ok(None)
}

async fn switch_pass(
    rotation: &mut RotationManager,
    cache: &CacheManager,
    backend: &dyn aura_core::wallpaper::WallpaperBackend,
    config: &aura_core::config::AuraConfig,
    mode: SwitchMode,
) -> Result<Option<String>> {
    switch_pass_targets(rotation, cache, backend, config, mode, None).await
}

/// Same as [`switch_pass`], but only refreshes the displays in `due` (indices
/// into the backend's monitor enumeration). Displays on a slower custom
/// interval keep the wallpaper they already have.
async fn switch_pass_targets(
    rotation: &mut RotationManager,
    cache: &CacheManager,
    backend: &dyn aura_core::wallpaper::WallpaperBackend,
    config: &aura_core::config::AuraConfig,
    mode: SwitchMode,
    due: Option<&HashSet<usize>>,
) -> Result<Option<String>> {
    if rotation.pool_size() == 0 {
        return Ok(None);
    }

    let started = std::time::Instant::now();

    // Query the display topology so each display can receive its own image,
    // and resolve what each display is supposed to follow: the collections its
    // manual switches tied it to, keyed on the stable display id.
    let monitor_identities = aura_core::wallpaper::monitor_identities_for(backend);
    let display_count = monitor_identities.len().max(1);
    let monitor_keys: Vec<String> = monitor_identities
        .iter()
        .map(|(key, _)| key.clone())
        .collect();
    let bindings: Vec<Vec<String>> = monitor_keys
        .iter()
        .map(|key| aura_core::state::monitor_binding(key))
        .collect();
    let bound_displays = bindings.iter().filter(|binding| !binding.is_empty()).count();
    let targets: Vec<usize> = match due {
        Some(indices) if !indices.is_empty() => (0..display_count)
            .filter(|index| indices.contains(index))
            .collect(),
        _ => (0..display_count).collect(),
    };

    let mut applied: Vec<(usize, PathBuf)> = Vec::with_capacity(targets.len());
    let mut applied_sources: Vec<PathBuf> = Vec::with_capacity(targets.len());
    let mut first_id: Option<String> = None;
    let mut attempts = 0;
    let mut skipped_not_cached = 0_usize;
    // One snapshot of the download caches for the whole scan: probing each
    // candidate on its own would re-list the directory every time.
    let mut cached_files = RemoteCacheIndex::default();
    let max_attempts = rotation.pool_size();

    while applied.len() < targets.len() && attempts < max_attempts {
        attempts += 1;
        let display = targets[applied.len()];
        let binding = bindings.get(display).cloned().unwrap_or_default();
        let candidate = match next_for_display(
            rotation,
            &binding,
            &config.image.sources,
            &mut cached_files,
            mode,
            &mut skipped_not_cached,
        ) {
            Some(candidate) => candidate,
            None => break,
        };
        let source_input = candidate.display_source();

        // Instant path: take the file only if it is already on disk, otherwise
        // hand the candidate back to the queue (the background prefetch will
        // fetch it) and try the next one.
        let resolved = if mode == SwitchMode::CachedOnly {
            match cached_files.cached_path(&candidate) {
                Some(path) => path,
                None => {
                    rotation.defer(&candidate.id);
                    skipped_not_cached += 1;
                    continue;
                }
            }
        } else {
            match candidate.resolve_local_path().await {
                Ok(Some(path)) => path,
                Ok(None) if matches!(candidate.origin, Origin::Rss) => {
                    warn!(id = %candidate.id, input = %source_input, "skipping RSS image with no downloadable content");
                    continue;
                }
                Ok(None) => {
                    warn!(id = %candidate.id, input = %source_input, "skipping image candidate with no local path");
                    continue;
                }
                Err(error) if matches!(candidate.origin, Origin::Rss) => {
                    warn!(
                        id = %candidate.id,
                        input = %source_input,
                        error = %error,
                        "failed to resolve RSS image, skipping candidate"
                    );
                    continue;
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to resolve {}", source_input));
                }
            }
        };

        // Decoding/re-encoding a 4K source is CPU bound. Run it on the blocking
        // pool so the async workers can still service tray clicks and timers.
        let processed = {
            let input = resolved.clone();
            let cache = (*cache).clone();
            let output_format = config.image.format;
            let jpeg_quality = config.image.jpeg_quality;
            tokio::task::spawn_blocking(move || {
                aura_core::image_pipeline::prepare_for_output(
                    &input,
                    &cache,
                    output_format,
                    jpeg_quality,
                )
            })
            .await
            .with_context(|| format!("image processing task failed for {}", resolved.display()))?
            .with_context(|| format!("failed to process {}", resolved.display()))?
        };

        if first_id.is_none() {
            first_id = Some(candidate.id.clone());
        }
        applied.push((display, processed));
        applied_sources.push(resolved);
    }

    if applied.is_empty() {
        return Ok(None);
    }

    let full_desktop = monitor_keys.is_empty() || due.is_none_or(|indices| indices.len() >= display_count);
    if full_desktop {
        let refs: Vec<&Path> = applied.iter().map(|(_, path)| path.as_path()).collect();
        backend
            .set_wallpapers(&refs)
            .with_context(|| format!("failed to set wallpapers across {} display(s)", refs.len()))?;
    } else {
        // A partial refresh must not disturb the other displays, so call the
        // per-monitor backend instead of the whole-desktop batch API.
        for (index, path) in &applied {
            backend
                .set_wallpaper_for_monitor(path.as_path(), *index)
                .with_context(|| format!("failed to set wallpaper on display {index}"))?;
        }
    }

    // Remember what each display is showing now, so the picker can outline the
    // current wallpaper with that display's identity colour — and, when the
    // user deletes it, switch exactly the displays that had it.
    //
    // The *source* file is recorded, not the processed path handed to the
    // backend: the picker's grid lists sources (local folders and the remote
    // download cache), so a transcode would otherwise never match a card.
    for ((display, _output), source) in applied.iter().zip(applied_sources.iter()) {
        if let Some((key, name)) = monitor_identities.get(*display) {
            aura_core::state::set_monitor_current(key, name, &source.to_string_lossy());
        }
    }

    // Every applied image was "used" — rotation and manual picks both feed the
    // picker's 最常用 sort. Keyed by the source file, which is what the picker
    // lists; the applied file may be a transcode of it.
    for source in &applied_sources {
        aura_core::state::record_wallpaper_use(source);
    }

    // Keep the download cache ahead of the rotation so the next switch also
    // finds a local file. Deliberately fire-and-forget: the switch above has
    // already been applied.
    spawn_remote_prefetch(
        rotation,
        cache,
        config.image.format,
        config.image.jpeg_quality,
        skipped_not_cached,
    );

    info!(
        id = %first_id.as_deref().unwrap_or(""),
        displays = applied.len(),
        bound_displays,
        mode = ?mode,
        skipped_not_cached,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "wallpaper updated across displays"
    );

    Ok(first_id)
}

/// Stable display ids for the collection bindings, one per display the switch
/// loop will fill.
///
/// When the backend cannot enumerate displays (or reports none), every display
/// collapses onto one shared `default` identity — the same case in which
/// `set_wallpapers` applies a single wallpaper to the whole desktop.
/// Open the main window by spawning `aura.exe --ui-worker`. The daemon and the
/// window are the same binary in different lifetimes; a live window worker
/// absorbs repeated requests, and a failed spawn only logs (the user can retry).
#[cfg(windows)]
fn open_main_window(
    ui_worker_handle: &mut Option<aura_core::ipc::WorkerHandle>,
    ui_ipc: Option<&aura_core::ipc::IpcEndpoint>,
    config_path: &Path,
    tab: i32,
) {
    if let Some(handle) = ui_worker_handle {
        if handle.is_alive() {
            // The window process stays resident (hidden) after close, so the
            // daemon only has to tell it to come back — no launch cost at all.
            if let Some(endpoint) = ui_ipc {
                if endpoint.send_show(tab) {
                    info!(tab, "asked the resident window process to show itself");
                    return;
                }
            }
            // Connected window process dropped its socket but has not exited
            // yet; fall through and let the next click try again.
            info!("main window process is alive but not reachable; ignoring request");
            return;
        }
    }
    let Some(endpoint) = ui_ipc else {
        warn!("the ui IPC server is unavailable; cannot open the main window");
        return;
    };
    match aura_core::ipc::spawn_ui_process(config_path, endpoint, tab) {
        Some(handle) => *ui_worker_handle = Some(handle),
        None => warn!("failed to spawn the window worker from this executable"),
    }
}

/// The next wallpaper for one display: from the display's own collections when
/// it follows any, otherwise the next entry of the shared queue.
///
/// In `CachedOnly` mode a collection pick must be on disk like any other; a
/// matching but not-yet-downloaded candidate goes back into the queue and the
/// scan moves on. When the display's collections hold nothing usable this
/// cycle, the shared queue takes over — "prefer the collection", not "only the
/// collection".
fn next_for_display(
    rotation: &mut RotationManager,
    binding: &[String],
    sources: &[aura_core::config::SourceConfig],
    cached_files: &mut RemoteCacheIndex,
    mode: SwitchMode,
    skipped_not_cached: &mut usize,
) -> Option<ImageCandidate> {
    if binding.is_empty() {
        return rotation.next();
    }

    for _ in 0..rotation.pool_size() {
        // No (more) queued entry matches the binding this cycle: fall through
        // to the shared queue instead of leaving the display untouched.
        let Some(candidate) = rotation.next_matching(|candidate| {
            aura_core::monitor_collections::candidate_in_collections(candidate, binding, sources)
        }) else {
            break;
        };
        let on_disk = if mode == SwitchMode::CachedOnly {
            cached_files.cached_path(&candidate).is_some()
        } else {
            true
        };
        if on_disk {
            return Some(candidate);
        }
        rotation.defer(&candidate.id);
        *skipped_not_cached += 1;
    }

    // The display's collections are drained (or nothing in them is on disk
    // yet): fall through to the shared queue so the display still gets a
    // fresh wallpaper this pass.
    rotation.next()
}

/// How far into the rotation queue the background pump looks per trigger.
const PREFETCH_LOOKAHEAD: usize = 8;
/// How many upcoming wallpapers to keep sitting on disk. A switch consumes up
/// to one per display, so this is the buffer the instant switch lives off; it
/// also caps how much the background stream pulls per trigger. Kept small so
/// startup does not start a long download train right after the tray appears.
const PREFETCH_WINDOW: usize = 8;
/// Fresh downloads started per pass.
const PREFETCH_PER_PASS: usize = 4;
/// Parallel downloads inside a pass.
const PREFETCH_CONCURRENCY: usize = 2;
/// Give up draining after this many consecutive passes that brought nothing in
/// (network down, proxy unreachable): the stream resumes on the next trigger.
const PREFETCH_MAX_EMPTY_PASSES: usize = 3;
const PREFETCH_EMPTY_BACKOFF: Duration = Duration::from_secs(20);

/// Background "pull the stream" worker.
///
/// The interactive switch only ever uses wallpapers that are already on disk,
/// so this is what fills that cache: it pulls the next candidates that still
/// need a download — queue order first, then the rest of the pool — and warms
/// their processed output as well so a click does not have to transcode either.
/// Runs off the switch path and never blocks it.
fn spawn_remote_prefetch(
    rotation: &RotationManager,
    cache: &CacheManager,
    output_format: aura_core::config::OutputFormat,
    jpeg_quality: u8,
    freshly_skipped: usize,
) {
    if rotation.pool_size() == 0 {
        return;
    }

    // Snapshot on the caller thread (cheap clones), do the disk probing and
    // the downloads inside the spawned task.
    let queued = rotation.upcoming(PREFETCH_LOOKAHEAD);
    let queued_ids: HashSet<String> = queued.iter().map(|candidate| candidate.id.clone()).collect();
    let mut candidates = queued;
    candidates.extend(
        rotation
            .candidates()
            .into_iter()
            .filter(|candidate| !queued_ids.contains(&candidate.id)),
    );
    let cache = cache.clone();

    tokio::spawn(async move {
        let mut remaining = candidates;
        let mut pulled = 0_usize;
        let mut empty_passes = 0_usize;
        let mut announced = false;

        while !remaining.is_empty() && pulled < PREFETCH_WINDOW {
            let mut cached_files = RemoteCacheIndex::default();
            let mut pass: Vec<ImageCandidate> = Vec::new();
            let mut rest: Vec<ImageCandidate> = Vec::new();

            for candidate in remaining.drain(..) {
                // Local files and already downloaded images need no pulling.
                if !candidate.is_prefetchable() || cached_files.cached_path(&candidate).is_some() {
                    continue;
                }
                if pass.len() >= PREFETCH_PER_PASS {
                    rest.push(candidate);
                } else {
                    pass.push(candidate);
                }
            }

            if pass.is_empty() {
                break;
            }

            if !announced {
                announced = true;
                info!(
                    window = PREFETCH_WINDOW,
                    freshly_skipped,
                    "pulling wallpapers into the local cache in the background"
                );
            }

            let fetched = prefetch_batch(
                pass,
                PREFETCH_CONCURRENCY,
                cache.clone(),
                output_format,
                jpeg_quality,
            )
            .await;

            if fetched == 0 {
                empty_passes += 1;
                if empty_passes >= PREFETCH_MAX_EMPTY_PASSES {
                    warn!(
                        pending = rest.len(),
                        "background wallpaper prefetch made no progress, pausing until the next switch"
                    );
                    break;
                }
                tokio::time::sleep(PREFETCH_EMPTY_BACKOFF).await;
            } else {
                empty_passes = 0;
                pulled += fetched;
            }

            remaining = rest;
        }
    });
}

/// Download `candidates` with at most `concurrency` in flight; returns how many
/// ended up on disk.
async fn prefetch_batch(
    candidates: Vec<ImageCandidate>,
    concurrency: usize,
    cache: CacheManager,
    output_format: aura_core::config::OutputFormat,
    jpeg_quality: u8,
) -> usize {
    use tokio::task::JoinSet;

    let mut queue = candidates.into_iter();
    let mut tasks: JoinSet<bool> = JoinSet::new();
    let mut fetched = 0_usize;

    loop {
        while tasks.len() < concurrency.max(1) {
            let Some(candidate) = queue.next() else { break };
            let cache = cache.clone();
            tasks.spawn(async move {
                let source_input = candidate.display_source();
                match candidate.resolve_local_path().await {
                    Ok(Some(path)) => {
                        let shown_path = path.display().to_string();
                        let prepared = tokio::task::spawn_blocking(move || {
                            aura_core::image_pipeline::prepare_for_output(
                                &path,
                                &cache,
                                output_format,
                                jpeg_quality,
                            )
                        })
                        .await;
                        match prepared {
                            Ok(Ok(_)) => true,
                            Ok(Err(error)) => {
                                warn!(
                                    path = %shown_path,
                                    error = %error,
                                    "failed to prepare a prefetched wallpaper"
                                );
                                false
                            }
                            Err(error) => {
                                warn!(
                                    path = %shown_path,
                                    error = %error,
                                    "prefetch image task failed"
                                );
                                false
                            }
                        }
                    }
                    Ok(None) => false,
                    Err(error) => {
                        warn!(
                            input = %source_input,
                            error = %error,
                            "background wallpaper prefetch failed"
                        );
                        false
                    }
                }
            });
        }

        if tasks.is_empty() {
            break;
        }
        if let Some(Ok(on_disk)) = tasks.join_next().await {
            if on_disk {
                fetched += 1;
            }
        }
    }

    fetched
}

fn count_images_by_origin(candidates: &[ImageCandidate]) -> (u64, u64) {
    let mut local_images_count = 0_u64;
    let mut remote_images_count = 0_u64;

    for candidate in candidates {
        match candidate.origin {
            Origin::File | Origin::Directory => local_images_count += 1,
            Origin::Rss => remote_images_count += 1,
        }
    }

    (local_images_count, remote_images_count)
}

fn merge_with_existing_remote_candidates(
    rotation: &RotationManager,
    mut local_candidates: Vec<ImageCandidate>,
) -> Vec<ImageCandidate> {
    let mut seen: HashSet<String> = local_candidates
        .iter()
        .map(|candidate| candidate.id.clone())
        .collect();
    for candidate in rotation.candidates() {
        if matches!(candidate.origin, Origin::Rss) && seen.insert(candidate.id.clone()) {
            local_candidates.push(candidate);
        }
    }
    local_candidates
}

/// Does `profile` remember this wallpaper as the one currently on screen?
///
/// `path_key` is the source file the picker lists; `converted` is the
/// processed copy `prepare_for_output` would make from it. New builds record
/// the source path, while older builds wrote the processed copy, so both have
/// to match or deleting the card would leave the image on screen.
fn profile_shows_wallpaper(
    profile: &aura_core::state::MonitorProfile,
    path_key: &str,
    converted: Option<&str>,
) -> bool {
    profile.current_wallpaper.as_deref().is_some_and(|current| {
        current.eq_ignore_ascii_case(path_key)
            || converted.is_some_and(|converted| current.eq_ignore_ascii_case(converted))
    })
}

fn persist_state(
    state_store: &StateStore,
    rotation: &RotationManager,
    favorites: &[String],
    last_image_id: Option<String>,
) -> Result<()> {    let mut persisted = rotation.export_state();
    persisted.favorites = favorites.to_vec();
    persisted.last_image_id = last_image_id;
    persisted.blocked_cache_keys = aura_core::state::block_snapshot();
    persisted.monitor_profiles = aura_core::state::monitor_profiles_snapshot();
    persisted.collection_prefs = aura_core::state::collection_prefs_snapshot();
    persisted.active_collections = aura_core::state::active_collections_snapshot();
    persisted.collection_sort_index = aura_core::state::collection_sort_index();
    persisted.monitor_order = aura_core::state::monitor_order_snapshot();
    persisted.wallpaper_order = aura_core::state::wallpaper_order_snapshot();
    persisted.wallpaper_usage = aura_core::state::usage_snapshot();
    state_store.save(&persisted)?;
    // The resident window process has its own copy of these globals; hand it
    // the authoritative snapshot so the picker's current-wallpaper frame and
    // front-of-grid pinning follow what is actually on screen. No-op when no
    // window is connected.
    if let Some(endpoint) = UI_ENDPOINT.get() {
        endpoint.send_monitor_profiles(&persisted.monitor_profiles);
    }
    Ok(())
}

fn parse_cli_options(args: &[String]) -> Result<CliOptions> {
    let mut tray_enabled = true;
    let mut debug_terminal = false;
    let mut print_version = false;
    let mut squirrel_event = None;
    let mut config_arg: Option<String> = None;

    for arg in args {
        if arg == "--no-tray" {
            tray_enabled = false;
            continue;
        }
        if arg == "--debug" {
            debug_terminal = true;
            continue;
        }
        if arg == "--version" {
            print_version = true;
            continue;
        }
        if let Some(event) = SquirrelEvent::from_flag(arg) {
            if squirrel_event.is_some() {
                anyhow::bail!("only one squirrel lifecycle flag is supported");
            }
            squirrel_event = Some(event);
            continue;
        }

        if arg.starts_with('-') {
            anyhow::bail!("unknown flag: {arg}");
        }

        if config_arg.is_some() {
            anyhow::bail!("only one config path positional argument is supported");
        }
        config_arg = Some(arg.clone());
    }

    let config_path = if print_version {
        match config_arg {
            Some(config_arg) => expand_tilde(&config_arg)?,
            None => PathBuf::new(),
        }
    } else if let Some(config_arg) = config_arg {
        expand_tilde(&config_arg)?
    } else {
        default_user_config_path()?
    };

    Ok(CliOptions {
        config_path,
        tray_enabled,
        debug_terminal,
        print_version,
        squirrel_event,
    })
}

fn expand_tilde(path: &str) -> Result<PathBuf> {
    if path == "~" || path.starts_with("~/") || path.starts_with("~\\") {
        let home = aura_core_dirs::home_dir().context("failed to resolve home directory")?;
        if path == "~" {
            return Ok(home);
        }
        let suffix = &path[2..];
        return Ok(home.join(suffix));
    }
    Ok(PathBuf::from(path))
}

fn default_user_config_path() -> Result<PathBuf> {
    let home = aura_core_dirs::home_dir().context("failed to resolve home directory")?;
    Ok(home.join(".config").join("aura.hcl"))
}

fn default_pictures_dir() -> Result<PathBuf> {
    if let Some(path) = aura_core_dirs::picture_dir() {
        return Ok(path);
    }
    let home = aura_core_dirs::home_dir().context("failed to resolve home directory for Pictures path")?;
    Ok(home.join("Pictures"))
}

fn ensure_config_exists(config_path: &Path) -> Result<bool> {
    let pictures = default_pictures_dir()?;
    ensure_config_exists_with_pictures(config_path, &pictures)
}

fn ensure_config_exists_with_pictures(config_path: &Path, pictures_dir: &Path) -> Result<bool> {
    if config_path.exists() {
        return Ok(false);
    }

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
    }
    fs::create_dir_all(pictures_dir).with_context(|| {
        format!(
            "failed to create pictures directory {}",
            pictures_dir.display()
        )
    })?;

    let payload = aura_core::config::default_hcl(pictures_dir);
    let tmp_path = config_path.with_extension("tmp");
    fs::write(&tmp_path, payload)
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;
    fs::rename(&tmp_path, config_path)
        .with_context(|| format!("failed to create config {}", config_path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aura_core::cache::CacheManager;
    use aura_core::config::{
        AuraConfig, ImageConfig, OutputFormat, RendererMode, ShaderColorSpace, ShaderConfig,
        ShaderDesktopScope, UpdaterConfig,
    };
    use aura_core::sources::rss::test_support::{ResponseSpec, TestServer};
    use aura_core::wallpaper::WallpaperBackend;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;
    use tempfile::tempdir;

    #[test]
    fn reload_keeps_current_shader_when_shader_config_is_unchanged() {
        let tmp = tempdir().unwrap();
        let shader_config = test_shader_config("gradient_glossy");
        let mut config = test_config(tmp.path());
        config.renderer = RendererMode::Shader;
        config.shader = Some(shader_config.clone());

        let action = determine_reload_renderer_action(
            ActiveMode::Shader,
            true,
            Some(&shader_config),
            &config,
        );

        assert_eq!(action, ReloadRendererAction::KeepCurrentShader);
    }

    #[test]
    fn reload_applies_shader_config_when_shader_settings_change() {
        let tmp = tempdir().unwrap();
        let current_shader = test_shader_config("gradient_glossy");
        let mut config = test_config(tmp.path());
        config.renderer = RendererMode::Shader;
        config.shader = Some(ShaderConfig {
            name: "silk".to_string(),
            ..current_shader.clone()
        });

        let action = determine_reload_renderer_action(
            ActiveMode::Shader,
            true,
            Some(&current_shader),
            &config,
        );

        assert_eq!(
            action,
            ReloadRendererAction::ApplyShaderConfig(config.shader.clone().unwrap())
        );
    }

    #[test]
    fn reload_starts_shader_when_switching_from_image_mode() {
        let tmp = tempdir().unwrap();
        let shader_config = test_shader_config("gradient_glossy");
        let mut config = test_config(tmp.path());
        config.renderer = RendererMode::Shader;
        config.shader = Some(shader_config.clone());

        let action = determine_reload_renderer_action(ActiveMode::Image, false, None, &config);

        assert_eq!(action, ReloadRendererAction::StartShader(shader_config));
    }

    #[test]
    fn reload_stops_shader_when_switching_to_image_mode() {
        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());

        let action = determine_reload_renderer_action(ActiveMode::Shader, true, None, &config);

        assert_eq!(action, ReloadRendererAction::StopShader);
    }

    #[test]
    fn creates_missing_config_with_wallhaven_source() {
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join(".config").join("aura.hcl");
        let pictures = tmp.path().join("Pictures");

        let created = ensure_config_exists_with_pictures(&config_path, &pictures).unwrap();
        assert!(created);
        assert!(config_path.exists());
        assert!(pictures.exists());

        let text = fs::read_to_string(&config_path).unwrap();
        let parsed = aura_core::config::parse_from_str(&text, &config_path).unwrap();
        assert_eq!(parsed.image.sources.len(), 1);
        match &parsed.image.sources[0] {
            aura_core::config::SourceConfig::Wallhaven {
                sorting, top_range, ..
            } => {
                assert_eq!(sorting.as_deref(), Some("toplist"));
                assert_eq!(top_range.as_deref(), Some("1M"));
            }
            _ => panic!("expected Wallhaven source in generated config"),
        }
    }

    #[test]
    fn does_not_overwrite_existing_config() {
        let tmp = tempdir().unwrap();
        let config_path = tmp.path().join(".config").join("aura.hcl");
        let pictures = tmp.path().join("Pictures");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(&config_path, "image = { timer = 300, sources = [] }\n").unwrap();

        let created = ensure_config_exists_with_pictures(&config_path, &pictures).unwrap();
        assert!(!created);
    }

    #[test]
    fn cli_defaults_to_tray_with_default_path() {
        let options = parse_cli_options(&[]).unwrap();
        assert!(options.tray_enabled);
        assert!(!options.debug_terminal);
        assert!(!options.print_version);
        assert_eq!(options.squirrel_event, None);
        assert_eq!(options.config_path.file_name().unwrap(), "aura.hcl");
    }

    #[test]
    fn cli_supports_no_tray_flag() {
        let options = parse_cli_options(&["--no-tray".to_string()]).unwrap();
        assert!(!options.tray_enabled);
        assert!(!options.debug_terminal);
        assert!(!options.print_version);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_debug_flag() {
        let options = parse_cli_options(&["--debug".to_string()]).unwrap();
        assert!(options.tray_enabled);
        assert!(options.debug_terminal);
        assert!(!options.print_version);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_version_flag() {
        let options = parse_cli_options(&["--version".to_string()]).unwrap();
        assert!(!options.debug_terminal);
        assert!(options.print_version);
        assert_eq!(options.squirrel_event, None);
        assert!(options.config_path.as_os_str().is_empty());
    }

    #[test]
    fn cli_supports_version_with_no_tray() {
        let options =
            parse_cli_options(&["--version".to_string(), "--no-tray".to_string()]).unwrap();
        assert!(options.print_version);
        assert!(!options.tray_enabled);
        assert!(!options.debug_terminal);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_debug_with_version_and_no_tray() {
        let options = parse_cli_options(&[
            "--debug".to_string(),
            "--version".to_string(),
            "--no-tray".to_string(),
        ])
        .unwrap();
        assert!(options.print_version);
        assert!(!options.tray_enabled);
        assert!(options.debug_terminal);
        assert_eq!(options.squirrel_event, None);
    }

    #[test]
    fn cli_supports_squirrel_install_flag() {
        let options = parse_cli_options(&["--squirrel-install".to_string()]).unwrap();
        assert_eq!(options.squirrel_event, Some(SquirrelEvent::Install));
    }

    #[test]
    fn cli_supports_squirrel_firstrun_flag() {
        let options = parse_cli_options(&["--squirrel-firstrun".to_string()]).unwrap();
        assert_eq!(options.squirrel_event, Some(SquirrelEvent::Firstrun));
    }

    #[test]
    fn cli_rejects_multiple_squirrel_flags() {
        let result = parse_cli_options(&[
            "--squirrel-install".to_string(),
            "--squirrel-updated".to_string(),
        ]);
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn try_switch_once_downloads_current_rss_and_prefetches_next() {
        let server = TestServer::start();
        server.set_response(
            "/current.png",
            ResponseSpec::ok("image/png", tiny_png_bytes()),
        );
        server.set_response("/next.png", ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");
        let current = ImageCandidate::rss(
            "current".to_string(),
            server.url("/current.png"),
            download_dir.clone(),
            None,
        );
        let next = ImageCandidate::rss(
            "next".to_string(),
            server.url("/next.png"),
            download_dir,
            None,
        );

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![current, next]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec!["current".to_string(), "next".to_string()],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        let backend = RecordingBackend::default();
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::AllowDownload)
                .await
                .unwrap();

        assert_eq!(selected, Some("current".to_string()));
        assert_eq!(backend.calls(), 0, "the per-monitor path is always used");
        assert_eq!(backend.batches().len(), 1);
        assert_eq!(server.hits("/current.png"), 1);

        for _ in 0..200 {
            if server.hits("/next.png") > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        assert_eq!(server.hits("/next.png"), 1);
    }

    #[tokio::test]
    async fn try_switch_once_skips_failed_rss_candidate_and_uses_next() {
        let server = TestServer::start();
        server.set_response("/good.png", ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");
        let fallback_local = tmp.path().join("fallback.png");
        fs::write(&fallback_local, tiny_png_bytes()).unwrap();

        let failed = ImageCandidate::rss(
            "failed".to_string(),
            server.url("/missing.png"),
            download_dir.clone(),
            None,
        );
        let good = ImageCandidate::rss(
            "good".to_string(),
            server.url("/good.png"),
            download_dir,
            None,
        );
        let local =
            ImageCandidate::local("local".to_string(), Origin::Directory, fallback_local, None);

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![failed, good, local]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec![
                "failed".to_string(),
                "good".to_string(),
                "local".to_string(),
            ],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        let backend = RecordingBackend::default();
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::AllowDownload)
                .await
                .unwrap();

        assert_eq!(selected, Some("good".to_string()));
        assert_eq!(backend.calls(), 0, "the per-monitor path is always used");
        assert_eq!(backend.batches().len(), 1);
        assert_eq!(server.hits("/missing.png"), 1);
        assert_eq!(server.hits("/good.png"), 1);
    }

    #[tokio::test]
    async fn try_switch_once_applies_distinct_wallpapers_per_monitor() {
        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let img_a = tmp.path().join("a.png");
        let img_b = tmp.path().join("b.png");
        let img_c = tmp.path().join("c.png");
        for path in [&img_a, &img_b, &img_c] {
            fs::write(path, tiny_png_bytes()).unwrap();
        }

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![
            ImageCandidate::local("a".to_string(), Origin::Directory, img_a, None),
            ImageCandidate::local("b".to_string(), Origin::Directory, img_b, None),
            ImageCandidate::local("c".to_string(), Origin::Directory, img_c, None),
        ]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec![
                "a".to_string(),
                "b".to_string(),
                "c".to_string(),
            ],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        let backend = RecordingBackend::with_monitors(3);
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::AllowDownload)
                .await
                .unwrap();

        assert_eq!(selected, Some("a".to_string()));
        assert_eq!(
            backend.calls(),
            0,
            "per-monitor mode must not use the legacy single-wallpaper path"
        );
        let batches = backend.batches();
        assert_eq!(batches.len(), 1, "one set_wallpapers call expected");
        assert_eq!(batches[0].len(), 3, "one wallpaper per monitor expected");
        assert!(batches[0].iter().all(|p| p.exists()));
    }

    /// A backend with fixed, non-default display ids, so a test's collection
    /// binding cannot leak into the other tests' default-named displays.
    struct KeyedBackend {
        keys: Vec<String>,
        batches: Mutex<Vec<Vec<PathBuf>>>,
    }

    impl KeyedBackend {
        fn new(keys: &[&str]) -> Self {
            Self {
                keys: keys.iter().map(|key| (*key).to_string()).collect(),
                batches: Mutex::new(Vec::new()),
            }
        }

        fn batches(&self) -> Vec<Vec<PathBuf>> {
            self.batches.lock().unwrap().clone()
        }
    }

    impl WallpaperBackend for KeyedBackend {
        fn set_wallpaper(&self, path: &Path) -> Result<()> {
            assert!(path.exists());
            self.batches.lock().unwrap().push(vec![path.to_path_buf()]);
            Ok(())
        }

        fn monitor_count(&self) -> Result<usize> {
            Ok(self.keys.len())
        }

        fn monitor_ids(&self) -> Result<Vec<String>> {
            Ok(self.keys.clone())
        }

        fn set_wallpapers(&self, wallpapers: &[&Path]) -> Result<()> {
            for path in wallpapers {
                assert!(path.exists());
            }
            self.batches
                .lock()
                .unwrap()
                .push(wallpapers.iter().map(|p| p.to_path_buf()).collect());
            Ok(())
        }
    }

    /// A display bound to a collection must draw its wallpaper from that
    /// collection first, while an unbound display keeps drawing from the
    /// shared queue. PNG sources pass the pipeline through unchanged, so the
    /// applied batch names the exact source files.
    #[tokio::test]
    async fn switch_prefers_a_bound_displays_own_collection() {
        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let collection_dir = tmp.path().join("collection");
        fs::create_dir_all(&collection_dir).unwrap();
        let in_a = collection_dir.join("in-a.png");
        let in_b = collection_dir.join("in-b.png");
        let outside = tmp.path().join("outside.png");
        for path in [&in_a, &in_b, &outside] {
            fs::write(path, tiny_png_bytes()).unwrap();
        }
        config.image.sources = vec![aura_core::config::SourceConfig::Directory {
            path: collection_dir.clone(),
            recursive: true,
            extensions: None,
        }];

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![
            ImageCandidate::local("in-a".to_string(), Origin::Directory, in_a.clone(), None),
            ImageCandidate::local(
                "outside".to_string(),
                Origin::Directory,
                outside.clone(),
                None,
            ),
            ImageCandidate::local("in-b".to_string(), Origin::Directory, in_b, None),
        ]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec![
                "in-a".to_string(),
                "outside".to_string(),
                "in-b".to_string(),
            ],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        // Display "bound-test-0" was manually switched to a wallpaper from the
        // collection folder before, so it follows that collection now; the
        // other display follows nothing.
        let collection =
            aura_core::monitor_collections::collection_id_for_path(&in_a, &config.image.sources);
        aura_core::state::record_monitor_apply(
            "bound-test-0",
            "测试屏",
            &in_a.to_string_lossy(),
            Some(collection),
        );

        let backend = KeyedBackend::new(&["bound-test-0", "bound-test-1"]);
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::AllowDownload)
                .await
                .unwrap();

        assert_eq!(selected, Some("in-a".to_string()));
        let batches = backend.batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(
            batches[0],
            vec![in_a.clone(), outside],
            "the bound display draws from its collection, the unbound one from the shared queue"
        );

        aura_core::state::forget_monitor_collections("bound-test-0");
        aura_core::state::clear_monitor_history("bound-test-0");
    }

    /// The picker lists source files (local folders and the remote download
    /// cache). A switch must record that source as the display's current
    /// wallpaper, not the processed copy handed to the backend — otherwise the
    /// picked display's card never shows its frame, never pins to the front,
    /// and deleting it does not switch the display.
    #[tokio::test]
    async fn switch_records_the_source_file_not_the_processed_copy() {
        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        config.image.format = OutputFormat::Jpg;
        let cache = CacheManager::new(&config).unwrap();

        let source = tmp.path().join("source.png");
        fs::write(&source, tiny_png_bytes()).unwrap();
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![ImageCandidate::local(
            "source".to_string(),
            Origin::Directory,
            source.clone(),
            None,
        )]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec!["source".to_string()],
            ..Default::default()
        });

        let backend = KeyedBackend::new(&["source-path-test-0"]);
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::AllowDownload)
                .await
                .unwrap();
        assert_eq!(selected, Some("source".to_string()));

        // The backend really received a processed .jpg copy ...
        let applied = backend.batches();
        assert_eq!(applied.len(), 1);
        assert_eq!(
            applied[0][0].extension().and_then(|ext| ext.to_str()),
            Some("jpg"),
            "a png source under jpg output must be transcoded before applying"
        );

        // ... while the display remembers the source the grid lists.
        let profile = aura_core::state::monitor_profiles_snapshot()
            .into_iter()
            .find(|profile| profile.monitor_key == "source-path-test-0")
            .expect("a switch records every display's current wallpaper");
        assert_eq!(
            profile.current_wallpaper.as_deref(),
            Some(source.to_string_lossy().as_ref()),
            "the recorded path must be the picker-visible source, not the processed copy"
        );
        assert_eq!(profile.monitor_name, "显示器 1");
    }

    /// Deleting a card must recognize both the source path recorded by this
    /// build and the processed copy older builds stored.
    #[test]
    fn delete_matches_the_source_path_or_the_legacy_processed_copy() {
        let mut profile = aura_core::state::MonitorProfile::default();
        profile.current_wallpaper = Some("C:/pics/source.jpg".to_string());
        assert!(profile_shows_wallpaper(&profile, "c:/PICS/source.jpg", None));

        profile.current_wallpaper = Some("C:/cache/processed/hash.jpg".to_string());
        assert!(!profile_shows_wallpaper(
            &profile,
            "C:/pics/source.png",
            Some("C:/cache/processed/other.jpg")
        ));
        assert!(profile_shows_wallpaper(
            &profile,
            "C:/pics/source.png",
            Some("c:/cache/PROCESSED/hash.jpg")
        ));
    }

    /// When a display's collection holds nothing on disk yet, the shared queue
    /// must still fill the display instead of leaving it untouched.
    #[tokio::test]
    async fn bound_display_falls_back_to_the_shared_queue() {
        let tmp = tempdir().unwrap();
        let mut config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();

        let outside = tmp.path().join("outside.png");
        fs::write(&outside, tiny_png_bytes()).unwrap();
        config.image.sources = vec![aura_core::config::SourceConfig::Directory {
            path: tmp.path().join("empty-collection"),
            recursive: true,
            extensions: None,
        }];

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![ImageCandidate::local(
            "outside".to_string(),
            Origin::Directory,
            outside.clone(),
            None,
        )]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec!["outside".to_string()],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        // The display follows a collection with no candidates in the pool.
        aura_core::state::record_monitor_apply(
            "fallback-test-0",
            "测试屏",
            "C:/nowhere/gone.png",
            Some("dir:c:/nowhere".to_string()),
        );

        let backend = KeyedBackend::new(&["fallback-test-0"]);
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::AllowDownload)
                .await
                .unwrap();

        assert_eq!(selected, Some("outside".to_string()));
        let batches = backend.batches();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0], vec![outside]);

        aura_core::state::forget_monitor_collections("fallback-test-0");
        aura_core::state::clear_monitor_history("fallback-test-0");
    }

    #[tokio::test]
    async fn instant_switch_uses_cached_files_without_touching_the_network() {
        let server = TestServer::start();
        server.set_response(
            "/fetched.png",
            ResponseSpec::ok("image/png", tiny_png_bytes()),
        );

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");
        fs::create_dir_all(&download_dir).unwrap();

        // One remote candidate whose file is already in the download cache ...
        let cached_url = server.url("/cached.png");
        fs::write(
            cached_wallpaper_path(&download_dir, &cached_url),
            tiny_png_bytes(),
        )
        .unwrap();
        let cached = ImageCandidate::rss("cached".to_string(), cached_url, download_dir.clone(), None);
        // ... and one that would need a download. It sits first in the queue.
        let uncached = ImageCandidate::rss(
            "uncached".to_string(),
            server.url("/fetched.png"),
            download_dir,
            None,
        );

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![uncached, cached]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec!["uncached".to_string(), "cached".to_string()],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        let backend = RecordingBackend::default();
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::CachedOnly)
                .await
                .unwrap();

        assert_eq!(selected, Some("cached".to_string()));
        assert_eq!(
            server.hits("/fetched.png"),
            0,
            "an interactive switch must not download anything"
        );
        assert_eq!(backend.batches().len(), 1, "the cached file is applied right away");

        // The candidate that was skipped is not burnt: it is still queued, so a
        // later switch picks it up once the background prefetch has it.
        let queued: Vec<String> = rotation
            .upcoming(10)
            .into_iter()
            .map(|candidate| candidate.id)
            .collect();
        assert_eq!(queued, vec!["uncached".to_string()]);
    }

    #[tokio::test]
    async fn instant_switch_falls_back_to_download_when_nothing_is_cached() {
        let server = TestServer::start();
        server.set_response("/only.png", ResponseSpec::ok("image/png", tiny_png_bytes()));

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");

        let only = ImageCandidate::rss(
            "only".to_string(),
            server.url("/only.png"),
            download_dir,
            None,
        );
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![only]);
        rotation.restore_state(&PersistedState {
            remaining_queue: vec!["only".to_string()],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        let backend = RecordingBackend::default();
        let selected =
            try_switch_once(&mut rotation, &cache, &backend, &config, SwitchMode::CachedOnly)
                .await
                .unwrap();

        assert_eq!(selected, Some("only".to_string()));
        assert_eq!(server.hits("/only.png"), 1);
    }

    #[tokio::test]
    async fn background_prefetch_pulls_upcoming_wallpapers_off_the_switch_path() {
        let server = TestServer::start();
        for path in ["/one.png", "/two.png", "/three.png", "/already.png"] {
            server.set_response(path, ResponseSpec::ok("image/png", tiny_png_bytes()));
        }

        let tmp = tempdir().unwrap();
        let config = test_config(tmp.path());
        let _cache = CacheManager::new(&config).unwrap();
        let download_dir = tmp.path().join("rss");

        // One candidate is already in the download cache: the pump must leave
        // it alone instead of re-fetching it.
        let cached_url = server.url("/already.png");
        fs::create_dir_all(&download_dir).unwrap();
        fs::write(
            cached_wallpaper_path(&download_dir, &cached_url),
            tiny_png_bytes(),
        )
        .unwrap();

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(
            ["/one.png", "/two.png", "/three.png", "/already.png"]
                .iter()
                .map(|path| {
                    ImageCandidate::rss(
                        path.trim_start_matches('/').to_string(),
                        server.url(path),
                        download_dir.clone(),
                        None,
                    )
                })
                .collect(),
        );
        rotation.restore_state(&PersistedState {
            remaining_queue: vec![
                "one".to_string(),
                "two".to_string(),
                "three".to_string(),
                "already".to_string(),
            ],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        spawn_remote_prefetch(
            &rotation,
            &_cache,
            aura_core::config::OutputFormat::Png,
            90,
            0,
        );

        for _ in 0..200 {
            if ["/one.png", "/two.png", "/three.png"]
                .iter()
                .all(|path| server.hits(path) > 0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        for path in ["/one.png", "/two.png", "/three.png"] {
            assert_eq!(server.hits(path), 1, "{path} should be prefetched exactly once");
        }
        assert_eq!(
            server.hits("/already.png"),
            0,
            "an image that is already cached must not be downloaded again"
        );
    }

    /// Name the download cache gives a remote image: `blake3(url).<ext>`.
    fn cached_wallpaper_path(download_dir: &Path, image_url: &str) -> PathBuf {
        let hash = blake3::hash(image_url.as_bytes()).to_hex().to_string();
        download_dir.join(format!("{hash}.png"))
    }

    #[derive(Default)]
    struct RecordingBackend {
        calls: Mutex<Vec<PathBuf>>,
        batches: Mutex<Vec<Vec<PathBuf>>>,
        monitors: Mutex<Option<usize>>,
    }

    impl RecordingBackend {
        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }

        fn with_monitors(monitors: usize) -> Self {
            let backend = Self::default();
            *backend.monitors.lock().unwrap() = Some(monitors);
            backend
        }

        fn batches(&self) -> Vec<Vec<PathBuf>> {
            self.batches.lock().unwrap().clone()
        }
    }

    impl WallpaperBackend for RecordingBackend {
        fn set_wallpaper(&self, path: &Path) -> Result<()> {
            assert!(path.exists());
            self.calls.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }

        fn monitor_count(&self) -> Result<usize> {
            Ok(self.monitors.lock().unwrap().unwrap_or(1))
        }

        fn set_wallpapers(&self, wallpapers: &[&Path]) -> Result<()> {
            for path in wallpapers {
                assert!(path.exists());
            }
            self.batches
                .lock()
                .unwrap()
                .push(wallpapers.iter().map(|p| p.to_path_buf()).collect());
            Ok(())
        }
    }

    fn test_config(base: &Path) -> AuraConfig {
        AuraConfig {
            image: ImageConfig {
                timer: Duration::from_secs(300),
                remote_update_timer: Duration::from_secs(3600),
                sources: Vec::new(),
                format: OutputFormat::Png,
                jpeg_quality: 90,
            },
            updater: UpdaterConfig {
                enabled: false,
                check_interval: Duration::from_secs(6 * 3600),
                feed_url: "https://github.com/hmerritt/aura/releases/latest/download".to_string(),
            },
            rss_feeds: Vec::new(),
            cache_dir: base.join("cache"),
            state_file: base.join("state.json"),
            log_level: "info".to_string(),
            max_cache_bytes: 1024 * 1024,
            max_cache_age: Duration::from_secs(24 * 60 * 60),
            renderer: RendererMode::Image,
            shader: None,
            proxy: None,
            tray_double_click: aura_core::config::TrayDoubleClickAction::Next,
        }
    }

    fn test_shader_config(name: &str) -> ShaderConfig {
        ShaderConfig {
            name: name.to_string(),
            target_fps: 60,
            resolution: 100,
            mouse_enabled: false,
            desktop_scope: ShaderDesktopScope::Virtual,
            color_space: ShaderColorSpace::Unorm,
        }
    }

    fn tiny_png_bytes() -> Vec<u8> {
        let image: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(1, 1, Rgba([10, 20, 30, 255]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }
}
