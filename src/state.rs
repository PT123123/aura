use crate::errors::Result;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};

/// Rotation, favorite and blocklist state kept between runs.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    pub remaining_queue: Vec<String>,
    pub shown_ids: Vec<String>,
    pub last_image_id: Option<String>,
    #[serde(default)]
    pub favorites: Vec<String>,
    /// Cache keys of images the user deleted from the picker, sorted for a
    /// stable state file.
    ///
    /// A remote candidate's cached file name is `blake3(image_url)`, so the file
    /// stem of the deleted file identifies that image across refreshes. Without
    /// this list the next source refresh re-discovers the URL and the prefetch
    /// pump downloads straight back what the user just cleared.
    #[serde(default)]
    pub blocked_cache_keys: Vec<String>,
    /// Per-display collections and manual-switch history, so each display
    /// keeps following the kinds of wallpapers the user set on it.
    #[serde(default)]
    pub monitor_profiles: Vec<MonitorProfile>,
    /// Display names in the order the user arranged them in the picker.
    /// Names (not device paths) because the reordered chips are what the drag
    /// callback sees; unknown or missing entries fall back to enumeration
    /// order, so hot-plugging a display can't strand the list.
    #[serde(default)]
    pub monitor_order: Vec<String>,
    /// Wallpaper paths in the order the user dragged the picker's cards into
    /// (the "拖动顺序" sort). New wallpapers the order never mentions keep
    /// sorting newest-first behind the arranged ones.
    #[serde(default)]
    pub wallpaper_order: Vec<String>,
    /// How often each wallpaper has been applied (rotation or manual), for the
    /// picker's "最常用" sort. Sorted by path so the state file stays stable.
    #[serde(default)]
    pub wallpaper_usage: Vec<UsageEntry>,
}

/// One wallpaper's usage counter for the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageEntry {
    pub path: String,
    pub count: u64,
    /// Unix seconds of the most recent apply.
    pub last_used: u64,
}

/// How many usage entries the state file keeps at most. Each entry is one
/// applied wallpaper; pruning the lowest counts bounds the file when a cache
/// churns for months.
pub const MAX_USAGE_ENTRIES: usize = 8192;

/// One manual "apply" a user made on a display, newest first in the profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorHistoryEntry {
    /// The image file that was applied.
    pub path: String,
    /// Collection the image was identified with (`dir:…` / `remote:…`), which
    /// is what ties the display to a group of wallpapers.
    #[serde(default)]
    pub collection: Option<String>,
    /// Unix seconds of the apply.
    pub applied_at: u64,
}

/// What a single display remembers: every manual wallpaper the user set on it
/// and the collections that memory binds the display to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorProfile {
    /// Stable display id (the Windows device path) so a binding survives
    /// reboots, re-ordering and hot-plugging; `default` when the platform
    /// cannot identify displays individually.
    pub monitor_key: String,
    /// Human-readable display name as last seen, for display only.
    #[serde(default)]
    pub monitor_name: String,
    /// Manual applies, newest first, capped at [`MAX_MONITOR_HISTORY`].
    #[serde(default)]
    pub history: Vec<MonitorHistoryEntry>,
    /// Collections the display follows, most recently used first, capped at
    /// [`MAX_MONITOR_COLLECTIONS`]. Rotation prefers these over the shared pool.
    #[serde(default)]
    pub collections: Vec<String>,
}

/// Manual switches remembered per display. Old entries only inflate the state
/// file, so a generous but finite cap keeps it small.
pub const MAX_MONITOR_HISTORY: usize = 60;
/// Collections one display follows. Each new manual apply moves its collection
/// to the front, so the cap only ever drops the collections the user has not
/// touched in the longest time.
pub const MAX_MONITOR_COLLECTIONS: usize = 12;

/// Process-wide per-display profiles, shared by the main loop (owns rotation +
/// persistence) and the picker window (records applies as they are clicked),
/// mirroring how [`BLOCKLIST`] lets both sides agree on deleted wallpapers.
pub static MONITOR_PROFILES: LazyLock<RwLock<Vec<MonitorProfile>>> =
    LazyLock::new(|| RwLock::new(Vec::new()));

pub fn load_monitor_profiles(profiles: &[MonitorProfile]) {
    let mut guard = monitor_profiles_guard();
    *guard = profiles.to_vec();
}

/// The profiles sorted by monitor key, so the state file is stable across runs.
pub fn monitor_profiles_snapshot() -> Vec<MonitorProfile> {
    let mut profiles = monitor_profiles_guard().clone();
    profiles.sort_by(|a, b| a.monitor_key.cmp(&b.monitor_key));
    profiles
}

/// The collections one display currently follows, most recently used first.
pub fn monitor_binding(monitor_key: &str) -> Vec<String> {
    monitor_profiles_guard()
        .iter()
        .find(|profile| profile.monitor_key == monitor_key)
        .map(|profile| profile.collections.clone())
        .unwrap_or_default()
}

/// Record a manual apply on a display: the wallpaper goes into the history and
/// its collection is moved to the front of the display's bindings.
///
/// Recording the same wallpaper twice in a row (the picker records the click
/// optimistically and the main loop repeats it once the wallpaper really was
/// applied) only refreshes the newest entry's timestamp instead of duplicating
/// it, so double records collapse into one.
pub fn record_monitor_apply(
    monitor_key: &str,
    monitor_name: &str,
    path: &str,
    collection: Option<String>,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let mut guard = monitor_profiles_guard();
    let profile = match guard.iter_mut().find(|p| p.monitor_key == monitor_key) {
        Some(profile) => profile,
        None => {
            guard.push(MonitorProfile {
                monitor_key: monitor_key.to_string(),
                ..MonitorProfile::default()
            });
            guard.last_mut().expect("just pushed")
        }
    };
    profile.monitor_name = monitor_name.to_string();

    match profile.history.first_mut() {
        Some(newest) if newest.path == path => newest.applied_at = now,
        _ => {
            profile.history.insert(
                0,
                MonitorHistoryEntry {
                    path: path.to_string(),
                    collection: collection.clone(),
                    applied_at: now,
                },
            );
            profile.history.truncate(MAX_MONITOR_HISTORY);
        }
    }

    if let Some(collection) = collection {
        profile.collections.retain(|bound| bound != &collection);
        profile.collections.insert(0, collection);
        profile.collections.truncate(MAX_MONITOR_COLLECTIONS);
    }
}

/// Stop a display from following its collections. History is kept: the user
/// asked to unbind, not to forget. Returns whether there was anything bound.
pub fn forget_monitor_collections(monitor_key: &str) -> bool {
    let mut guard = monitor_profiles_guard();
    guard
        .iter_mut()
        .find(|profile| profile.monitor_key == monitor_key)
        .map(|profile| {
            let had = !profile.collections.is_empty();
            profile.collections.clear();
            had
        })
        .unwrap_or(false)
}

/// Drop every remembered switch of a display. Returns how many were removed.
pub fn clear_monitor_history(monitor_key: &str) -> usize {
    let mut guard = monitor_profiles_guard();
    guard
        .iter_mut()
        .find(|profile| profile.monitor_key == monitor_key)
        .map(|profile| std::mem::take(&mut profile.history).len())
        .unwrap_or(0)
}

fn monitor_profiles_guard() -> std::sync::RwLockWriteGuard<'static, Vec<MonitorProfile>> {
    MONITOR_PROFILES
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Process-wide display order chosen by dragging the picker's chips.
/// Keyed by display name, applied everywhere the backend's enumeration order
/// reaches the user or the rotation: the chip row, the per-monitor apply, and
/// the per-display wallpaper assignment in a switch.
pub static MONITOR_ORDER: LazyLock<RwLock<Vec<String>>> =
    LazyLock::new(|| RwLock::new(Vec::new()));

pub fn load_monitor_order(order: &[String]) {
    let mut guard = monitor_order_guard();
    *guard = order.to_vec();
}

pub fn monitor_order_snapshot() -> Vec<String> {
    monitor_order_guard().clone()
}

/// Re-arrange `(key, name)` display pairs by the saved name order.
///
/// Each stored name consumes only the first not-yet-used entry carrying it, so
/// duplicate names (two fallbacks "显示器 2") cannot desync the pair. Names the
/// order does not mention — a newly hot-plugged display, a renamed EDID — stay
/// at the back in enumeration order.
pub fn reorder_display_pairs(pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    if pairs.len() < 2 {
        return pairs;
    }
    let order = monitor_order_snapshot();
    if order.is_empty() {
        return pairs;
    }

    let mut remaining: Vec<Option<(String, String)>> = pairs.into_iter().map(Some).collect();
    let mut ordered: Vec<(String, String)> = Vec::with_capacity(remaining.len());
    for name in &order {
        if let Some(slot) = remaining
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|(_, entry)| entry == name))
        {
            ordered.extend(slot.take());
        }
    }
    ordered.extend(remaining.into_iter().filter_map(|slot| slot));
    ordered
}

fn monitor_order_guard() -> std::sync::RwLockWriteGuard<'static, Vec<String>> {
    MONITOR_ORDER
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Process-wide wallpaper order chosen by dragging the picker's cards.
/// Keyed by full path, consumed by the picker's manual sort; paths that no
/// longer exist simply never match, so stale entries are harmless.
pub static WALLPAPER_ORDER: LazyLock<RwLock<Vec<String>>> =
    LazyLock::new(|| RwLock::new(Vec::new()));

pub fn load_wallpaper_order(order: &[String]) {
    let mut guard = wallpaper_order_guard();
    *guard = order.to_vec();
}

pub fn wallpaper_order_snapshot() -> Vec<String> {
    wallpaper_order_guard().clone()
}

fn wallpaper_order_guard() -> std::sync::RwLockWriteGuard<'static, Vec<String>> {
    WALLPAPER_ORDER
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Process-wide usage counters, keyed by wallpaper path. The main loop records
/// every apply (rotation or manual); the picker reads a snapshot for its
/// "最常用" sort.
pub static USAGE: LazyLock<RwLock<HashMap<String, (u64, u64)>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Hydrate the usage counters from the state file.
pub fn load_usage(entries: &[UsageEntry]) {
    let mut guard = usage_guard();
    guard.clear();
    guard.extend(
        entries
            .iter()
            .map(|entry| (entry.path.clone(), (entry.count, entry.last_used))),
    );
}

/// Record one apply of `path`: the counter grows and the last-used timestamp
/// refreshes.
pub fn record_wallpaper_use(path: &Path) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let key = path.to_string_lossy().into_owned();
    let mut guard = usage_guard();
    let entry = guard.entry(key).or_insert((0, now));
    entry.0 = entry.0.saturating_add(1);
    entry.1 = now;
}

/// The usage counters as state-file entries, path-sorted and capped: the
/// lowest counts go first when the cap is exceeded.
pub fn usage_snapshot() -> Vec<UsageEntry> {
    let mut entries: Vec<UsageEntry> = usage_guard()
        .iter()
        .map(|(path, (count, last_used))| UsageEntry {
            path: path.clone(),
            count: *count,
            last_used: *last_used,
        })
        .collect();
    if entries.len() > MAX_USAGE_ENTRIES {
        entries.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| b.last_used.cmp(&a.last_used))
        });
        entries.truncate(MAX_USAGE_ENTRIES);
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

fn usage_guard() -> std::sync::RwLockWriteGuard<'static, HashMap<String, (u64, u64)>> {
    USAGE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Process-wide blocklist. The main loop, the source refresh and the settings
/// window all need it, and threading a lock through the fifteen existing
/// `persist_state` call sites would cost more than the global.
pub static BLOCKLIST: LazyLock<RwLock<HashSet<String>>> =
    LazyLock::new(|| RwLock::new(HashSet::new()));

pub fn load_blocklist(keys: &[String]) {
    let mut guard = blocklist_guard();
    guard.clear();
    guard.extend(keys.iter().cloned());
}

pub fn block_snapshot() -> Vec<String> {
    let mut keys: Vec<String> = blocklist_guard().iter().cloned().collect();
    keys.sort();
    keys
}

pub fn block_cache_key(key: &str) {
    blocklist_guard().insert(key.to_string());
}

/// Drop the whole blocklist and report how many entries were cleared.
pub fn clear_blocklist() -> usize {
    let mut guard = blocklist_guard();
    let cleared = guard.len();
    guard.clear();
    cleared
}

fn blocklist_guard() -> std::sync::RwLockWriteGuard<'static, HashSet<String>> {
    BLOCKLIST
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The blocklist key of a file: its name without the extension, which for the
/// remote cache is the hash of the image URL.
///
/// Returns `None` for anything without a usable file stem so a local-source
/// deletion never injects a meaningless key.
pub fn cache_key_of(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // Remote cache names are 64-character blake3 hex digests.
    if stem.len() == 64 && stem.chars().all(|character| character.is_ascii_hexdigit()) {
        Some(stem.to_ascii_lowercase())
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct StateStore {
    path: PathBuf,
}

impl StateStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn load(&self) -> Result<PersistedState> {
        if !self.path.exists() {
            return Ok(PersistedState::default());
        }
        let data = fs::read_to_string(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        let state: PersistedState = serde_json::from_str(&data)
            .with_context(|| format!("failed to parse state {}", self.path.display()))?;
        Ok(state)
    }

    pub fn save(&self, state: &PersistedState) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let tmp = self.path.with_extension("tmp");
        let payload = serde_json::to_string_pretty(state)?;
        fs::write(&tmp, payload).with_context(|| format!("failed to write {}", tmp.display()))?;
        fs::rename(&tmp, &self.path).with_context(|| {
            format!("failed to atomically replace state {}", self.path.display())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Usage counters round-trip through the state file, applies refresh them
    /// in place, and the snapshot is path-sorted and capped at
    /// [`MAX_USAGE_ENTRIES`]. Kept in one test because [`USAGE`] is a
    /// process-global shared by parallel tests.
    #[test]
    fn wallpaper_usage_round_trips_and_caps() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state.json"));

        let mut state = PersistedState::default();
        state.wallpaper_usage = vec![
            UsageEntry {
                path: "b.png".to_string(),
                count: 3,
                last_used: 200,
            },
            UsageEntry {
                path: "a.png".to_string(),
                count: 9,
                last_used: 100,
            },
        ];
        store.save(&state).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.wallpaper_usage.len(), 2);

        load_usage(&loaded.wallpaper_usage);
        record_wallpaper_use(Path::new("a.png"));
        record_wallpaper_use(Path::new("c.png"));
        let snapshot = usage_snapshot();
        assert_eq!(
            snapshot.iter().map(|entry| entry.path.as_str()).collect::<Vec<_>>(),
            ["a.png", "b.png", "c.png"],
            "the snapshot is path-sorted for a stable state file"
        );
        let a = snapshot.iter().find(|entry| entry.path == "a.png").unwrap();
        assert_eq!(a.count, 10, "the counter accumulates");
        assert!(a.last_used >= 100, "the timestamp refreshes");

        // The cap keeps the highest counts / most recent stamps. Distinct
        // stamps because record timestamps share second granularity.
        load_usage(
            &(0..(MAX_USAGE_ENTRIES + 5))
                .map(|index| UsageEntry {
                    path: format!("file-{index:05}.png"),
                    count: 1,
                    last_used: index as u64,
                })
                .collect::<Vec<_>>(),
        );
        let snapshot = usage_snapshot();
        assert_eq!(snapshot.len(), MAX_USAGE_ENTRIES);
        assert!(
            snapshot.iter().all(|entry| entry.path != "file-00000.png"),
            "the oldest, least-used entries are pruned first"
        );
        load_usage(&[]);
    }

    /// The blocklist is the only way a deleted wallpaper stays deleted, so the
    /// key has to survive a save/load round trip — and an old state file that
    /// predates the field must still load.
    #[test]
    fn blocked_keys_round_trip_through_the_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state.json"));

        let mut state = PersistedState::default();
        state.blocked_cache_keys = vec!["b".repeat(64), "a".repeat(64)];
        store.save(&state).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.blocked_cache_keys, vec!["b".repeat(64), "a".repeat(64)]);

        let legacy = r#"{"remaining_queue":[],"shown_ids":[],"last_image_id":null,"favorites":["x"]}"#;
        fs::write(store.path.clone(), legacy).unwrap();
        let loaded = store.load().unwrap();
        assert!(loaded.blocked_cache_keys.is_empty(), "missing field must default");
        assert_eq!(loaded.favorites, vec!["x".to_string()]);
    }

    /// Only a remote cache file name is a usable key; a local photo the user
    /// keeps in their own folder must not inject a meaningless entry.
    #[test]
    fn cache_key_of_accepts_only_blake3_stems() {
        assert_eq!(cache_key_of(Path::new("my-wallpaper.png")), None);
        assert_eq!(cache_key_of(Path::new("short.png")), None);
        assert_eq!(cache_key_of(Path::new("no-extension-at-all")), None);

        let hex = "0123456789abcdef".repeat(4);
        assert_eq!(hex.len(), 64);
        assert_eq!(
            cache_key_of(Path::new(&format!("{hex}.jpg"))).as_deref(),
            Some(hex.as_str())
        );
        assert_eq!(
            cache_key_of(Path::new(&format!("{}.jpg", hex.to_uppercase()))).as_deref(),
            Some(hex.as_str()),
            "keys are lower-cased for stable comparison"
        );
        assert_eq!(
            cache_key_of(Path::new(&format!("{}zz.jpg", "a".repeat(62)))),
            None,
            "non-hex stem is not a cache key"
        );
    }

    /// The global set is shared with the main loop, so the block/clear
    /// expectations stay relative to one key. Kept in a single test: two
    /// parallel tests mutating one static set would race with each other.
    #[test]
    fn block_and_clear_track_the_global_set() {
        let key = format!("blocklist-test-{}", std::process::id());
        load_blocklist(&["z".to_string(), key.clone(), "m".to_string()]);
        let snapshot = block_snapshot();
        assert!(snapshot.contains(&key));
        assert_eq!(
            snapshot,
            vec![key.clone(), "m".to_string(), "z".to_string()],
            "the snapshot is sorted for a stable state file"
        );

        block_cache_key(&key);
        assert_eq!(
            block_snapshot().iter().filter(|k| *k == &key).count(),
            1,
            "blocking twice must not duplicate"
        );

        let cleared = clear_blocklist();
        assert!(cleared >= 1, "cleared {cleared}");
        assert!(!block_snapshot().contains(&key));
        assert_eq!(clear_blocklist(), 0, "clearing an empty set clears nothing");
    }

    /// The per-display profile list joins the state file next to the queue and
    /// the blocklist, and an old file without the field must still load.
    #[test]
    fn monitor_profiles_round_trip_through_the_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state.json"));

        let mut state = PersistedState::default();
        state.monitor_profiles = vec![MonitorProfile {
            monitor_key: r"\\?\DISPLAY#LEN8BA1#4&2c6c98d4&0&UID8388688".to_string(),
            monitor_name: "LEN160-3.2K".to_string(),
            history: vec![MonitorHistoryEntry {
                path: r"C:\cache\remote\abc.jpg".to_string(),
                collection: Some("remote:C:/cache/remote/abc".to_string()),
                applied_at: 1_700_000_000,
            }],
            collections: vec!["remote:C:/cache/remote/abc".to_string()],
        }];
        store.save(&state).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.monitor_profiles, state.monitor_profiles);

        let legacy = r#"{"remaining_queue":[],"shown_ids":[],"last_image_id":null}"#;
        fs::write(store.path.clone(), legacy).unwrap();
        let loaded = store.load().unwrap();
        assert!(loaded.monitor_profiles.is_empty(), "missing field must default");
    }

    /// The display order is keyed by name, survives a save/load round trip,
    /// and re-arranges enumeration pairs without desyncing a duplicate name.
    #[test]
    fn monitor_order_round_trips_and_reorders_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path().join("state.json"));

        let mut state = PersistedState::default();
        state.monitor_order = vec!["B".to_string(), "A".to_string()];
        store.save(&state).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.monitor_order, vec!["B".to_string(), "A".to_string()]);

        let legacy = r#"{"remaining_queue":[],"shown_ids":[],"last_image_id":null}"#;
        fs::write(store.path.clone(), legacy).unwrap();
        let loaded = store.load().unwrap();
        assert!(loaded.monitor_order.is_empty(), "missing field must default");

        load_monitor_order(&["B".to_string(), "A".to_string()]);
        let pairs = reorder_display_pairs(vec![
            ("key-a".to_string(), "A".to_string()),
            ("key-b".to_string(), "B".to_string()),
        ]);
        assert_eq!(
            pairs,
            vec![
                ("key-b".to_string(), "B".to_string()),
                ("key-a".to_string(), "A".to_string()),
            ]
        );

        // An unknown name is ignored; a display the order never mentions stays
        // at the back in enumeration order.
        load_monitor_order(&["C".to_string(), "A".to_string()]);
        let pairs = reorder_display_pairs(vec![
            ("key-a".to_string(), "A".to_string()),
            ("key-b".to_string(), "B".to_string()),
        ]);
        assert_eq!(
            pairs,
            vec![
                ("key-a".to_string(), "A".to_string()),
                ("key-b".to_string(), "B".to_string()),
            ]
        );

        // Duplicate names: each stored name consumes only the first unused pair.
        load_monitor_order(&["显示器 2".to_string(), "显示器 2".to_string(), "A".to_string()]);
        let pairs = reorder_display_pairs(vec![
            ("key-a".to_string(), "A".to_string()),
            ("key-1".to_string(), "显示器 2".to_string()),
            ("key-2".to_string(), "显示器 2".to_string()),
        ]);
        assert_eq!(
            pairs.iter().map(|(_, name)| name.as_str()).collect::<Vec<_>>(),
            vec!["显示器 2", "显示器 2", "A"],
            "both duplicates move ahead of A, in their enumeration order"
        );
        assert_eq!(
            pairs.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(),
            vec!["key-1", "key-2", "key-a"],
            "keys stay glued to their own name"
        );

        load_monitor_order(&[]);
    }

    /// The per-display memory is process-global and shared between the picker
    /// and the main loop, so the record/forget/clear expectations stay relative
    /// to one key. Kept in a single test: two parallel tests mutating one
    /// static list would race with each other.
    #[test]
    fn monitor_apply_tracks_history_and_collection_bindings() {
        let key = format!("monitor-test-{}", std::process::id());
        load_monitor_profiles(&[]);

        assert!(monitor_binding(&key).is_empty(), "no profile means no binding");

        record_monitor_apply(&key, "显示器 1", "C:/pics/a.jpg", Some("dir:c:/pics".into()));
        record_monitor_apply(&key, "显示器 1", "C:/pics/b.jpg", Some("dir:c:/pics".into()));
        record_monitor_apply(&key, "显示器 1", "C:/online/c.jpg", Some("remote:c:/online".into()));

        let snapshot = monitor_profiles_snapshot();
        let profile = snapshot.iter().find(|p| p.monitor_key == key).unwrap();
        assert_eq!(profile.monitor_name, "显示器 1");
        assert_eq!(
            profile.history.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            vec!["C:/online/c.jpg", "C:/pics/b.jpg", "C:/pics/a.jpg"],
            "history is newest first"
        );
        assert_eq!(
            profile.collections,
            vec!["remote:c:/online".to_string(), "dir:c:/pics".to_string()],
            "the newest apply's collection leads"
        );
        assert_eq!(
            monitor_binding(&key),
            vec!["remote:c:/online".to_string(), "dir:c:/pics".to_string()]
        );

        // Re-recording the newest wallpaper must refresh it, not duplicate it.
        record_monitor_apply(&key, "显示器 1", "C:/online/c.jpg", Some("remote:c:/online".into()));
        let profile = monitor_profiles_snapshot()
            .into_iter()
            .find(|p| p.monitor_key == key)
            .unwrap();
        assert_eq!(profile.history.len(), 3, "duplicate apply collapses");
        assert_eq!(profile.collections.len(), 2, "binding twice must not duplicate");

        // Unbinding keeps the history; clearing the history keeps the profile.
        assert!(forget_monitor_collections(&key));
        assert!(!forget_monitor_collections(&key), "nothing left to unbind");
        assert!(monitor_binding(&key).is_empty());
        let profile = monitor_profiles_snapshot()
            .into_iter()
            .find(|p| p.monitor_key == key)
            .unwrap();
        assert_eq!(profile.history.len(), 3, "unbinding must keep the history");

        assert_eq!(clear_monitor_history(&key), 3);
        assert_eq!(clear_monitor_history(&key), 0);
        let profile = monitor_profiles_snapshot()
            .into_iter()
            .find(|p| p.monitor_key == key)
            .unwrap();
        assert!(profile.history.is_empty() && profile.collections.is_empty());

        // The snapshot is key-sorted so the state file stays stable.
        record_monitor_apply("b-key", "B", "b.jpg", None);
        record_monitor_apply("a-key", "A", "a.jpg", None);
        let keys: Vec<String> = monitor_profiles_snapshot()
            .into_iter()
            .map(|p| p.monitor_key)
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }
}
