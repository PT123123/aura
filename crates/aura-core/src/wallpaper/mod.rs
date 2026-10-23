use crate::errors::Result;
use std::path::Path;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

pub trait WallpaperBackend: Send + Sync {
    fn set_wallpaper(&self, path: &Path) -> Result<()>;

    /// Number of displays the backend currently manages.
    ///
    /// Backends that cannot query the display topology default to `1`.
    fn monitor_count(&self) -> Result<usize> {
        Ok(1)
    }

    /// Apply a distinct wallpaper to every display.
    ///
    /// `wallpapers[i]` is applied to display `i` (wrapping around when there
    /// are fewer wallpapers than displays). The default implementation only
    /// supports a single shared wallpaper and applies `wallpapers[0]` to the
    /// whole desktop; backends that can address displays individually (e.g.
    /// Windows via `IDesktopWallpaper`) override this.
    fn set_wallpapers(&self, wallpapers: &[&Path]) -> Result<()> {
        let Some(first) = wallpapers.first() else {
            anyhow::bail!("no wallpapers provided")
        };
        self.set_wallpaper(first)
    }

    /// Human-readable names for the managed displays (e.g. "显示器 1").
    fn monitor_names(&self) -> Result<Vec<String>> {
        let count = self.monitor_count()?;
        Ok((0..count).map(|index| format!("显示器 {}", index + 1)).collect())
    }

    /// Stable identifiers for the managed displays, in the same order as
    /// [`WallpaperBackend::monitor_names`].
    ///
    /// Per-display collections are keyed on these in the state file, so a
    /// binding has to survive reboots and re-ordering: Windows reports each
    /// display's device interface path, which is stable, while backends that
    /// cannot do better fall back to the display name.
    fn monitor_ids(&self) -> Result<Vec<String>> {
        self.monitor_names()
    }

    /// Apply a wallpaper to a single display by index. The default backend
    /// cannot address individual displays and falls back to the shared path.
    fn set_wallpaper_for_monitor(&self, path: &Path, monitor_index: usize) -> Result<()> {
        let count = self.monitor_count()?;
        if monitor_index >= count {
            anyhow::bail!("monitor index {monitor_index} out of range ({count} displays)");
        }
        self.set_wallpaper(path)
    }
}

#[cfg(windows)]
pub fn default_backend() -> Box<dyn WallpaperBackend> {
    Box::new(windows::WindowsWallpaperBackend::new())
}

#[cfg(target_os = "linux")]
pub fn default_backend() -> Box<dyn WallpaperBackend> {
    Box::new(linux::LinuxWallpaperBackend)
}

#[cfg(target_os = "macos")]
pub fn default_backend() -> Box<dyn WallpaperBackend> {
    Box::new(macos::MacWallpaperBackend)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
struct UnsupportedWallpaperBackend;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
impl WallpaperBackend for UnsupportedWallpaperBackend {
    fn set_wallpaper(&self, _path: &Path) -> Result<()> {
        anyhow::bail!("wallpaper updates require Windows, GNOME, or KDE Plasma")
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn default_backend() -> Box<dyn WallpaperBackend> {
    Box::new(UnsupportedWallpaperBackend)
}

/// Stable display ids for the collection bindings, one per display the switch
/// loop will fill.
///
/// When the backend cannot enumerate displays (or reports none), every display
/// collapses onto one shared `default` identity — the same case in which
/// `set_wallpapers` applies a single wallpaper to the whole desktop.
pub fn monitor_keys_for(backend: &dyn WallpaperBackend) -> Vec<String> {
    monitor_identities_for(backend)
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

/// Parallel names and stable ids for the picker's display lists, in the user's
/// chosen display order. Names come first because the reorder keys on them —
/// they are what the chips show.
pub fn monitor_display_lists(backend: &dyn WallpaperBackend) -> (Vec<String>, Vec<String>) {
    let pairs = monitor_identities_for(backend);
    let names = pairs.iter().map(|(_, name)| name.clone()).collect();
    let keys = pairs.into_iter().map(|(key, _)| key).collect();
    (names, keys)
}

/// (id, name) pairs for recording a manual apply; the name is display-only.
///
/// Ordered by the user's dragged chip order when one is stored, so a switch
/// hands the first picked image to the display they consider first.
pub fn monitor_identities_for(backend: &dyn WallpaperBackend) -> Vec<(String, String)> {
    let keys = match backend.monitor_ids() {
        Ok(ids) if !ids.is_empty() => ids,
        _ => vec!["default".to_string()],
    };
    let names = backend.monitor_names().unwrap_or_default();
    let pairs = keys
        .into_iter()
        .enumerate()
        .map(|(index, key)| {
            let name = names
                .get(index)
                .cloned()
                .unwrap_or_else(|| format!("Display {}", index + 1));
            (key, name)
        })
        .collect::<Vec<_>>();
    crate::state::reorder_display_pairs(pairs)
}
