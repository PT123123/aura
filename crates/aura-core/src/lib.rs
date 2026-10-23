//! aura-core: the backend of the wallpaper engine.
//!
//! Everything the tray daemon (the `aura` binary) runs — configuration,
//! persisted state, image sources, rotation, the wallpaper backends, the
//! shader renderer, the tray, and the IPC server that the `aura-ui` window
//! process talks to. The window side lives in the `aura-ui` crate; it links
//! this crate but never the other way around.

pub mod cache;
pub mod config;
pub mod crash_capture;
pub mod crash_ui;
pub mod debug_capture;
pub mod errors;
pub mod image_pipeline;
pub mod installer;
#[cfg(target_os = "linux")]
pub mod linux_desktop;
pub mod logging;
#[cfg(target_os = "macos")]
pub mod macos_app;
#[cfg(any(target_os = "macos", test))]
pub mod macos_support;
pub mod ipc;
pub mod monitor_collections;
pub mod renderer;
pub mod rotation;
pub mod scheduler;
pub mod sources;
pub mod state;
pub mod tray;
pub mod updater;
pub mod version;
pub mod wallpaper;
