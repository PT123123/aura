//! Slint-based wallpaper picker window (Windows only).
//!
//! Lists every wallpaper currently available to aura (downloaded remote
//! cache images plus any local file/directory sources) as a thumbnail grid.
//!
//! On top of the grid the window offers:
//! - search plus source / minimum-resolution / sort filters and a
//!   favorites-only toggle,
//! - an always-visible display chooser so an image can be applied to any
//!   combination of monitors (or to all of them at once),
//! - an inline Wallhaven browse panel that loads only thumbnails for the whole
//!   requested batch; the full-size image is downloaded (and applied) when the
//!   user picks one.

use aura_core::cache::CacheManager;
use aura_core::config::SourceConfig;
use aura_core::errors::Result;
use aura_core::state::CollectionPref;
use crate::settings::{
    parse_color, AuraWindow, CollectionOption, FilterOption, MonitorChip, MonitorProfileRow,
    WallpaperCell, WallpaperRow,
};
use aura_core::sources::wallhaven::{WallhavenPreview, WallhavenSource};
use aura_core::sources::ImageCandidate;
use aura_core::tray::TrayEvent;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use slint::{
    Color, ComponentHandle, DataTransfer, Image as SlintImage, Model, ModelNotify, ModelRc,
    ModelTracker, SharedString, Timer, TimerMode, VecModel,
};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{info, warn};

/// Thumbnails are decoded RGBA in RAM while the window is open, so the long
/// edge is capped small on purpose: the grid cards render ~170-200px wide and
/// `image-fit: cover` upscales on the GPU, while every pixel saved is ~4 bytes
/// held for the whole window session. Applying a wallpaper never goes through
/// these — the OS is pointed at the full file on disk.
const THUMB_LONG_EDGE: u32 = 256;
/// Upper bound of the UI-thread thumbnail cache (FIFO). It only has to keep
/// the rows around the viewport warm across scrolls and re-filters — the
/// virtualized grid re-decodes anything else on demand — so this stays small:
/// ~128 × `THUMB_LONG_EDGE²` × 4 bytes worst case, independent of library size.
const THUMB_CACHE_MAX: usize = 128;
/// Push a progressive grid update after this many newly probed images.
const PROGRESS_BATCH: usize = 6;
/// Also flush a partially-filled batch this often, so fast (warm) probes do
/// not wait behind a slow (cold) one that is still decoding.
const PARTIAL_FLUSH: Duration = Duration::from_millis(120);
/// Upper bound on parallel probe workers. Warm thumbs are trivial IO and cold
/// thumbs are CPU-bound decode; both scale past 4 threads on any modern
/// machine. Workers run below normal priority, so the live wallpaper renderer
/// keeps its share even at full width.
/// Kept deliberately low: cold probes decode 4K sources, and eight of those at
/// once is enough to make a modest laptop stutter even at below-normal
/// priority. Warm/indexed probes are cheap, so the grid still fills quickly.
const MAX_SCAN_WORKERS: usize = 4;

/// Bumped whenever the window is hidden, so an in-flight scan stops instead of
/// decoding hundreds of wallpapers for a window nobody is looking at (the
/// window process stays resident now).
static SCAN_GENERATION: AtomicU64 = AtomicU64::new(0);
static SCAN_RUNNING: AtomicBool = AtomicBool::new(false);
/// Set while the window is hidden so a late fetch completion cannot kick off a
/// brand-new scan for a window nobody is looking at.
static SCAN_PAUSED: AtomicBool = AtomicBool::new(false);
/// Old browse thumbnails are tiny but accumulate across launches; clear them
/// once per window process, then leave the current session's files alone.
static PREVIEWS_CLEANED: AtomicBool = AtomicBool::new(false);

/// Re-run the (cheap, indexed/warm) scan when the hidden window is shown again,
/// so wallpapers downloaded while it was hidden appear. Set by `wire_picker`.
static REFRESH_ON_SHOW: Mutex<Option<Box<dyn Fn() + Send>>> = Mutex::new(None);
/// Refresh the grid's current-wallpaper frames after the daemon pushed new
/// per-display profiles over IPC. Set by `wire_picker`.
static PROFILES_PUSHED: Mutex<Option<Box<dyn Fn() + Send>>> = Mutex::new(None);
/// The sort slot meaning "the order the user dragged the cards into". Kept in
/// sync with the sort ComboBox model in `ui/settings.slint`.
const MANUAL_SORT_INDEX: i32 = 6;
/// The sort slot meaning "most-applied first" — the default. Kept in sync
/// with the sort ComboBox model in `ui/settings.slint`.
const USAGE_SORT_INDEX: i32 = 7;

thread_local! {
    /// Decoded thumbnails keyed by thumbnail file path, used by the grid
    /// model's `row_data` to keep the rows near the viewport warm. Bounded by
    /// `THUMB_CACHE_MAX` and cleared when the window closes.
    static THUMB_CACHE: RefCell<HashMap<String, SlintImage>> = RefCell::new(HashMap::new());

    /// Insertion order of the `THUMB_CACHE` keys, for FIFO eviction.
    static THUMB_CACHE_ORDER: RefCell<VecDeque<String>> = RefCell::new(VecDeque::new());

    /// Thumbnail paths whose decode is already queued/in flight, so a row that
    /// is re-rendered while its thumb is still loading does not queue it twice.
    static PENDING_THUMBS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());

    /// The window's grid model, so a decode finished on a worker can invalidate
    /// the row on the UI thread without capturing the non-`Send` model.
    static GRID_MODEL: RefCell<Option<Rc<GridModel>>> = RefCell::new(None);

    /// Rows that received a decoded thumbnail and still need one invalidation.
    /// A burst of decodes (maximize makes many rows visible at once) is folded
    /// into a single refresh per row instead of one repaint per thumbnail.
    static PENDING_ROW_REFRESH: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());
    static ROW_REFRESH_TIMER: RefCell<Option<Timer>> = RefCell::new(None);
}

/// One probeable wallpaper: everything the UI needs to render and filter it.
#[derive(Debug, Clone)]
struct PickerEntry {
    path: String,
    name: String,
    thumb_path: String,
    /// `true` when the image comes from a local file/directory source instead
    /// of the downloaded remote cache.
    local: bool,
    width: u32,
    height: u32,
    bytes: u64,
    modified: u64,
    /// Set for an online browse result that has only its thumbnail on disk.
    /// The full-size image is downloaded when the user applies it.
    preview_url: Option<String>,
    /// Collection this entry belongs to when it cannot be derived from
    /// `path`: browse previews have a URL as their path and a temp thumbnail,
    /// so they are pinned to the remote cache collection they will download to.
    collection_id: Option<String>,
}

impl PickerEntry {
    /// Longest edge, used by the minimum-resolution filter so that portrait
    /// wallpapers are not filtered out by their short edge.
    fn longest_edge(&self) -> u32 {
        self.width.max(self.height)
    }

    fn meta_text(&self) -> String {
        format!(
            "{}×{} · {}",
            self.width,
            self.height,
            format_bytes(self.bytes)
        )
    }
}

/// Current search / source / resolution / sort filter applied when rebuilding
/// the grid.
struct PickerFilter {
    search: String,
    favorites_only: bool,
    /// 0 = every source, 1 = remote cache only, 2 = local files only.
    source_index: i32,
    /// 0 = no minimum, otherwise the required longest edge in pixels.
    min_height: u32,
    /// 0 name A→Z, 1 name Z→A, 2 newest, 3 oldest, 4 resolution, 5 file size,
    /// 6 the dragged manual order, 7 most-applied (the default).
    sort_index: i32,
}

impl Default for PickerFilter {
    fn default() -> Self {
        Self {
            search: String::new(),
            favorites_only: false,
            source_index: 0,
            min_height: 0,
            // 最常用: the usage counters decide, and wallpapers that were
            // never applied fall back to newest-first.
            sort_index: USAGE_SORT_INDEX,
        }
    }
}

/// Host-side mirror of one selectable collection row.
#[derive(Debug, Clone)]
struct CollectionView {
    id: String,
    label: String,
    count: usize,
    recent: u64,
    interval_secs: i32,
    sort_index: Option<i32>,
}

/// On-disk memory of the Wallhaven browse panel, so closing the app never
/// makes the next run start over from page 1 and re-show what the user has
/// already seen. Only compact identifiers (see [`remote_seen_key`]) are
/// stored; wallpapers themselves stay in the cache/source folders.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RemoteBrowseMemory {
    /// 16-hex-char hashes of the image URLs already shown (older files hold
    /// the full URLs and are converted on load).
    #[serde(default)]
    seen: Vec<String>,
    #[serde(default)]
    cursors: Vec<RemoteBrowseCursor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RemoteBrowseCursor {
    signature: String,
    next_page: u32,
}

/// Keep the memory small: the last few panel selections plus every URL shown.
const MAX_REMOTE_SEEN: usize = 20_000;
const MAX_BROWSE_CURSORS: usize = 32;

/// Compact identifier of one browsed image: the first 16 hex chars of the
/// URL's blake3 hash. Short enough to keep the memory file tiny, wide enough
/// (64 bits) that a collision is irrelevant at the 20k-entry cap.
fn remote_seen_key(image_url: &str) -> String {
    let hash = aura_core::sources::rss::hash_image_url(image_url);
    hash[..16].to_string()
}

fn load_browse_memory(path: &Path) -> (HashSet<String>, HashMap<String, u32>) {
    let Ok(data) = std::fs::read_to_string(path) else {
        return Default::default();
    };
    let Ok(memory) = serde_json::from_str::<RemoteBrowseMemory>(&data) else {
        return Default::default();
    };
    (
        // Older files stored full URLs; fold them into the compact form so the
        // upgrade does not bring already-shown wallpapers back.
        memory
            .seen
            .into_iter()
            .map(|entry| {
                if is_remote_url(&entry) {
                    remote_seen_key(&entry)
                } else {
                    entry
                }
            })
            .collect(),
        memory
            .cursors
            .into_iter()
            .map(|cursor| (cursor.signature, cursor.next_page))
            .collect(),
    )
}

fn save_browse_memory(path: &Path, seen: &HashSet<String>, cursors: &HashMap<String, u32>) {
    let mut seen: Vec<String> = seen.iter().cloned().collect();
    seen.sort();
    let mut cursors: Vec<RemoteBrowseCursor> = cursors
        .iter()
        .map(|(signature, next_page)| RemoteBrowseCursor {
            signature: signature.clone(),
            next_page: *next_page,
        })
        .collect();
    cursors.sort_by(|a, b| a.signature.cmp(&b.signature));
    let memory = RemoteBrowseMemory { seen, cursors };
    // Compact (not pretty) JSON: the file is pure identifiers, so whitespace
    // would be the bulk of it.
    let Ok(payload) = serde_json::to_string(&memory) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, payload).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

struct PickerState {
    /// Every wallpaper probed so far. Entries are only ever appended (or the
    /// whole list rebuilt on delete), so an index into this vector stays valid
    /// for as long as the grid shows that row.
    entries: Vec<PickerEntry>,
    favorites: HashSet<String>,
    filter: PickerFilter,
    monitor_names: Vec<String>,
    /// Stable display ids, parallel to `monitor_names`; these key the
    /// per-display collection profiles in the state file.
    monitor_keys: Vec<String>,
    monitors: Vec<bool>,
    /// Indices into `entries`, in the exact order of the rows currently in the
    /// grid model. Keeping this around lets a freshly probed wallpaper be
    /// spliced into its sorted position instead of rebuilding the whole grid,
    /// which used to stall the UI thread (and the live wallpaper) on open.
    row_indices: Vec<usize>,
    /// Wallpaper paths in the order the user dragged the cards into (the
    /// "拖动顺序" sort). Entries this list never mentions keep sorting
    /// newest-first behind the arranged ones.
    manual_order: Vec<String>,
    /// Per-wallpaper apply counters (count, last-used unix secs), keyed by
    /// path, for the "最常用" sort.
    usage: HashMap<String, (u64, u64)>,
    /// Multi-select filters of the online fetch panel (categories / purity /
    /// ratios / formats), one `Vec<bool>` per group.
    fetch_filters: FetchFilters,
    /// The panel state (query + filters + sorting…) of the last browse in this
    /// window session: when it matches, the existing previews are kept and
    /// appended to instead of being replaced.
    fetch_signature: String,
    /// Next Wallhaven result page per browse signature, restored from disk so
    /// a restart continues the browse instead of re-reading page 1.
    remote_cursors: HashMap<String, u32>,
    /// Wallhaven image URLs already shown, restored from disk; every fetch
    /// filters them out so results never repeat across sessions.
    remote_seen: HashSet<String>,
    /// File backing the two fields above.
    browse_memory_path: PathBuf,
    /// Config sources, needed to derive a collection id for every wallpaper.
    sources: Vec<SourceConfig>,
    /// Collections discovered in the current library, in user-chosen order.
    collection_views: Vec<CollectionView>,
    active_collections: Vec<String>,
    collection_prefs: Vec<CollectionPref>,
    collection_sort: i32,
    /// Display identity colours / intervals, parallel to `monitor_names`.
    monitor_colors: Vec<String>,
    monitor_intervals: Vec<Option<u64>>,
    /// Wallpaper path -> (display colour, display name), for the coloured frame.
    monitor_apply: HashMap<String, (String, String)>,
}

/// The picker grid's model: rows of `cols` cards over the filtered, sorted
/// entries, built lazily.
///
/// Slint's ListView only materializes the rows in (or near) the viewport, and
/// [`Model::row_data`] decodes a row's thumbnails from their PNG files at that
/// moment — so the decoded pixels held in RAM track what is on screen instead
/// of the size of the library. The FIFO thumbnail cache keeps neighboring rows
/// warm so a small scroll does not re-decode anything.
///
/// Lives on the UI thread (an `Rc` shared by the window wiring and the
/// callbacks); the scan threads never touch it — they push entries into the
/// shared `PickerState` and the UI side calls [`GridModel::notify_reset`].
struct GridModel {
    state: Arc<Mutex<PickerState>>,
    notify: ModelNotify,
    /// Cards per row, mirrored from the window's `grid-cols` property.
    cols: Cell<usize>,
}

impl GridModel {
    fn new(state: Arc<Mutex<PickerState>>, cols: usize) -> Self {
        Self {
            state,
            notify: ModelNotify::default(),
            cols: Cell::new(cols.max(1)),
        }
    }

    /// Re-chunk when the window's column count changes; a reset is cheap now
    /// that only visible rows are instantiated.
    fn set_cols(&self, cols: usize) {
        let cols = cols.max(1);
        if self.cols.get() != cols {
            self.cols.set(cols);
            self.notify.reset();
        }
    }

    /// Tell the ListView the rows changed (row count and/or contents).
    fn notify_reset(&self) {
        self.notify.reset();
    }
}

impl Model for GridModel {
    type Data = WallpaperRow;

    fn row_count(&self) -> usize {
        let visible = self
            .state
            .lock()
            .map(|guard| guard.row_indices.len())
            .unwrap_or(0);
        visible.div_ceil(self.cols.get())
    }

    fn row_data(&self, row: usize) -> Option<WallpaperRow> {
        let cols = self.cols.get();
        let guard = self.state.lock().ok()?;
        let start = row.checked_mul(cols)?;
        let end = (start + cols).min(guard.row_indices.len());
        if start >= end {
            return None;
        }
        let cells: Vec<WallpaperCell> = guard.row_indices[start..end]
            .iter()
            .map(|&index| {
                let entry = &guard.entries[index];
                let thumb = thumbnail_for_row(&entry.thumb_path, row);
                WallpaperCell {
                    path: SharedString::from(entry.path.as_str()),
                    thumb,
                    name: SharedString::from(entry.name.as_str()),
                    favorited: guard.favorites.contains(entry.path.as_str()),
                    meta: SharedString::from(entry.meta_text()),
                    local: entry.local,
                    is_new: entry.preview_url.is_some(),
                    monitor_color: guard
                        .monitor_apply
                        .get(entry.path.as_str())
                        .map(|(color, _)| parse_color(color))
                        .unwrap_or_else(|| Color::from_argb_encoded(0)),
                    monitor_name: guard
                        .monitor_apply
                        .get(entry.path.as_str())
                        .map(|(_, name)| SharedString::from(name.as_str()))
                        .unwrap_or_default(),
                }
            })
            .collect();
        Some(WallpaperRow {
            cells: ModelRc::from(Rc::new(VecModel::from(cells))),
        })
    }

    fn set_row_data(&self, _row: usize, _data: WallpaperRow) {}

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// One option of the fetch panel: the Chinese label shown in the grid, the
/// value Wallhaven expects, and whether it is ticked.
struct FetchOption {
    label: &'static str,
    value: &'static str,
    selected: bool,
}

/// The four multi-select groups of the fetch panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FetchGroup {
    Categories,
    Purity,
    Ratios,
    Formats,
}

impl FetchGroup {
    fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Categories),
            1 => Some(Self::Purity),
            2 => Some(Self::Ratios),
            3 => Some(Self::Formats),
            _ => None,
        }
    }
}

/// A group's option list, in UI order.
fn fetch_options(group: FetchGroup) -> Vec<FetchOption> {
    let options: &[(&str, &str, bool)] = match group {
        FetchGroup::Categories => &[
            ("通用 general", "general", true),
            ("人物 people", "people", true),
            ("动漫 anime", "anime", true),
        ],
        FetchGroup::Purity => &[
            ("SFW 全年龄", "sfw", true),
            ("擦边 sketchy", "sketchy", false),
            ("成人 nsfw", "nsfw", false),
        ],
        FetchGroup::Ratios => &[
            ("16:9", "16x9", false),
            ("32:9 三屏", "32x9", false),
            ("21:9", "21x9", false),
            ("16:10", "16x10", false),
            ("4:3", "4x3", false),
            ("9:16 竖屏", "9x16", false),
        ],
        FetchGroup::Formats => &[
            ("jpg", "jpeg", false),
            ("png", "png", false),
            ("webp", "webp", false),
        ],
    };
    options
        .iter()
        .map(|(label, value, selected)| FetchOption {
            label,
            value,
            selected: *selected,
        })
        .collect()
}

/// Keeps the panel's tick boxes in sync with the UI chip models, so a reload of
/// the window starts from the same defaults and a toggle never drifts.
struct FetchFilters {
    groups: [Vec<FetchOption>; 4],
}

impl Default for FetchFilters {
    fn default() -> Self {
        Self {
            groups: [
                fetch_options(FetchGroup::Categories),
                fetch_options(FetchGroup::Purity),
                fetch_options(FetchGroup::Ratios),
                fetch_options(FetchGroup::Formats),
            ],
        }
    }
}

impl FetchFilters {
    fn group(&self, group: FetchGroup) -> &[FetchOption] {
        &self.groups[group as usize]
    }

    fn toggle(&mut self, group: FetchGroup, index: usize) {
        if let Some(option) = self.groups[group as usize].get_mut(index) {
            option.selected = !option.selected;
        }
    }

    /// The `a,b,c` list to hand to Wallhaven for this group. Categories and
    /// purity are also accepted in this spelled-out form by `normalize_flag`,
    /// so one helper covers all four groups.
    fn list(&self, group: FetchGroup) -> String {
        self.group(group)
            .iter()
            .filter(|option| option.selected)
            .map(|option| option.value)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Everything the picker needs from the running app.
pub struct PickerContext {
    pub cache: Arc<CacheManager>,
    pub local_sources: Vec<SourceConfig>,
    pub monitor_names: Vec<String>,
    /// Stable display ids parallel to `monitor_names`; these key the
    /// per-display collection profiles in the state file.
    pub monitor_keys: Vec<String>,
    pub favorites: Vec<String>,
    /// Wallpaper paths in the order the user dragged the picker's cards into.
    /// Empty until the first manual reorder; when set, the grid opens in this
    /// order instead of newest-first.
    pub wallpaper_order: Vec<String>,
    /// How often each wallpaper has been applied, for the "最常用" sort.
    pub usage: Vec<aura_core::state::UsageEntry>,
    /// Wallhaven defaults (API key, top range) taken from the config file so
    /// the fetch panel starts from the user's own source settings.
    pub default_wallhaven: Option<SourceConfig>,
    /// Where the browse panel remembers its seen URLs / page cursors. Lives
    /// beside the main state file so it survives restarts with the rest.
    pub browse_memory_path: PathBuf,
    pub tray_event_tx: UnboundedSender<TrayEvent>,
}

/// One in-flight "fetch more from Wallhaven" request built from the panel.
struct FetchRequest {
    query: Option<String>,
    categories: String,
    purity: String,
    sorting: String,
    top_range: String,
    atleast: Option<String>,
    ratios: Option<String>,
    formats: Option<String>,
    colors: Option<String>,
    order: Option<String>,
    max_items: usize,
    api_key: Option<String>,
}

/// Collect image files from local `File`/`Directory` sources.
pub fn collect_local_images(sources: &[SourceConfig]) -> Vec<PathBuf> {
    let mut images = Vec::new();
    for source in sources {
        match source {
            SourceConfig::File { path } => {
                if is_supported_image(path) {
                    images.push(path.clone());
                }
            }
            SourceConfig::Directory {
                path, recursive, ..
            } => {
                let walker = walkdir::WalkDir::new(path);
                let walker = if *recursive {
                    walker
                } else {
                    walker.max_depth(1)
                };
                for entry in walker.into_iter().flatten() {
                    let entry_path = entry.path();
                    if entry_path.is_file() && is_supported_image(entry_path) {
                        images.push(entry_path.to_path_buf());
                    }
                }
            }
            SourceConfig::Rss { .. } | SourceConfig::Wallhaven { .. } => {}
        }
    }
    images
}

/// Wire the wallpaper-picker behavior onto the merged application window.
///
/// The picker used to own its own `Window` + event loop on a dedicated thread.
/// Slint/winit binds the GUI platform to whichever thread first creates a
/// window, so opening a second window on a fresh thread could silently fail to
/// appear — the reported "clicking choose-background shows no popup" bug. It now
/// shares the single `AuraWindow` with the settings form, so this function only
/// installs the picker's callbacks, initial state and background scan; the
/// caller owns window creation and `ui.run()`.
pub fn wire_picker(ui: &AuraWindow, context: PickerContext) {
    let PickerContext {
        cache,
        local_sources,
        monitor_names,
        monitor_keys,
        favorites,
        wallpaper_order,
        usage,
        default_wallhaven,
        tray_event_tx,
        browse_memory_path,
    } = context;

    let (remote_seen, remote_cursors) = load_browse_memory(&browse_memory_path);

    // Show an empty grid immediately; thumbnails are probed on worker threads
    // and rows materialize as they scroll into view, so the UI never appears
    // stuck while a large cache is scanned.
    let state = Arc::new(Mutex::new(PickerState {
        entries: Vec::new(),
        favorites: favorites.iter().cloned().collect(),
        manual_order: wallpaper_order.clone(),
        usage: usage
            .iter()
            .map(|entry| (entry.path.clone(), (entry.count, entry.last_used)))
            .collect(),
        filter: PickerFilter::default(),
        monitors: vec![false; monitor_names.len()],
        monitor_names,
        monitor_keys,
        row_indices: Vec::new(),
        fetch_filters: FetchFilters::default(),
        fetch_signature: String::new(),
        remote_cursors,
        remote_seen,
        browse_memory_path,
        sources: local_sources.clone(),
        collection_views: Vec::new(),
        active_collections: aura_core::state::active_collections_snapshot(),
        collection_prefs: aura_core::state::collection_prefs_snapshot(),
        collection_sort: aura_core::state::collection_sort_index(),
        monitor_colors: Vec::new(),
        monitor_intervals: Vec::new(),
        monitor_apply: HashMap::new(),
    }));

    // The virtualized row model, chunked by the window's current column count.
    // A resize re-chunks it through `grid-cols-changed`.
    let model = Rc::new(GridModel::new(state.clone(), ui.get_grid_cols().max(1) as usize));
    GRID_MODEL.with(|cell| *cell.borrow_mut() = Some(model.clone()));
    ui.set_rows(ModelRc::from(model.clone()));
    {
        // Maximizing/minimizing animates the window and emits a burst of width
        // changes. Re-chunking on every one of those rebuilds the visible grid
        // many times per animation and shows up as a hitch, so only apply the
        // final column count once the resize has settled.
        let model_cols = model.clone();
        let pending_cols = Rc::new(Cell::new(ui.get_grid_cols().max(1) as usize));
        let resize_timer = Timer::default();
        ui.on_grid_cols_changed(move |cols| {
            pending_cols.set(cols.max(1) as usize);
            let model_cols = model_cols.clone();
            let pending_cols = pending_cols.clone();
            resize_timer.start(TimerMode::SingleShot, Duration::from_millis(120), move || {
                model_cols.set_cols(pending_cols.get());
            });
        });
    }

    // A stored drag order takes over as the default sort, so the grid opens
    // exactly the way the user last arranged it.
    if !wallpaper_order.is_empty() {
        if let Ok(mut guard) = state.lock() {
            guard.filter.sort_index = MANUAL_SORT_INDEX;
        }
        ui.set_sort_index(MANUAL_SORT_INDEX);
    }

    if let Ok(guard) = state.lock() {
        push_monitors(ui, &guard);
        push_fetch_filters(ui, &guard.fetch_filters);
    }
    ui.set_blocked_count(aura_core::state::block_snapshot().len() as i32);
    refresh_monitor_profiles(ui, &state);
    {
        let mut guard = state.lock().expect("picker state lock");
        rebuild_collection_views(&mut guard);
        push_collection_options(ui, &guard, None);
    }

    let weak = ui.as_weak();
    let state_chips = state.clone();
    ui.on_toggle_fetch_chip(move |group, index| {
        let Some(group) = FetchGroup::from_index(group) else {
            return;
        };
        let Ok(mut guard) = state_chips.lock() else {
            return;
        };
        guard.fetch_filters.toggle(group, index as usize);
        if let Some(ui) = weak.upgrade() {
            push_fetch_filters(&ui, &guard.fetch_filters);
        }
    });

    let tx_blocklist = tray_event_tx.clone();
    let weak_blocklist = ui.as_weak();
    ui.on_clear_blocklist(move || {
        if let Some(ui) = weak_blocklist.upgrade() {
            ui.set_blocked_count(0);
        }
        let _ = tx_blocklist.send(TrayEvent::ClearBlocklist);
    });

    let tx = tray_event_tx.clone();
    let state_apply_all = state.clone();
    let sources_apply_all = local_sources.clone();
    let cache_apply_all = cache.clone();
    let weak = ui.as_weak();
    ui.on_apply_all(move |path| {
        // Online preview: only the thumbnail exists. Download the full-size
        // image in the background and apply it when it lands; the daemon
        // records usage with the real cache path.
        if is_remote_url(&path) {
            if let Some(ui) = weak.upgrade() {
                release_hidden_window_memory();
                let _ = ui.hide();
            }
            let tx = tx.clone();
            let status_weak = weak.clone();
            download_original_for_preview(
                cache_apply_all.clone(),
                path.to_string(),
                move |local| {
                    let _ = tx.send(TrayEvent::ApplyWallpaper(local));
                },
                move |error| {
                    push_action_status(&status_weak, format!("在线壁纸下载失败，未应用：{error}"));
                },
            );
            return;
        }
        // Record before the window closes: every display is about to see this
        // manual switch, so each one's collection memory takes the image in.
        // The main loop repeats the record once the wallpaper is really
        // applied; identical records collapse into one.
        if let Ok(guard) = state_apply_all.lock() {
            record_for_displays(&guard, &sources_apply_all, &path, None);
        }
        let _ = tx.send(TrayEvent::ApplyWallpaper(PathBuf::from(path.as_str())));
        if let Some(ui) = weak.upgrade() {
            release_hidden_window_memory();
            let _ = ui.hide();
        }
    });

    let tx = tray_event_tx.clone();
    let state_apply_monitor = state.clone();
    let sources_apply_monitor = local_sources.clone();
    let cache_apply_monitor = cache.clone();
    let weak = ui.as_weak();
    ui.on_apply_to_monitor(move |path, monitor_index| {
        let monitor_key = state_apply_monitor
            .lock()
            .ok()
            .map(|guard| monitor_key_at(&guard.monitor_keys, monitor_index as usize));
        let Some(monitor_key) = monitor_key else { return };
        if let Some(ui) = weak.upgrade() {
            ui.set_action_status(SharedString::from("正在提交应用…"));
        }
        if is_remote_url(&path) {
            let tx = tx.clone();
            let key = monitor_key.clone();
            let status_weak = weak.clone();
            download_original_for_preview(
                cache_apply_monitor.clone(),
                path.to_string(),
                move |local| {
                    let _ = tx.send(TrayEvent::ApplyWallpaperToMonitor(local, key));
                },
                move |error| {
                    push_action_status(&status_weak, format!("在线壁纸下载失败，未应用：{error}"));
                },
            );
            return;
        }
        if let Ok(guard) = state_apply_monitor.lock() {
            record_for_displays(&guard, &sources_apply_monitor, &path, Some(monitor_index as usize));
        }
        let _ = tx.send(TrayEvent::ApplyWallpaperToMonitor(
            PathBuf::from(path.as_str()),
            monitor_key,
        ));
        if let Some(ui) = weak.upgrade() {
            refresh_monitor_profiles(&ui, &state_apply_monitor);
        }
    });

    // Copy a wallpaper into the collection folder a display follows, so it
    // joins that display's rotation without switching the current wallpaper.
    let state_collection = state.clone();
    let cache_collection = cache.clone();
    let weak = ui.as_weak();
    ui.on_add_to_monitor_collection(move |path, monitor_index| {
        let Ok(guard) = state_collection.lock() else {
            return;
        };
        let key = monitor_key_at(&guard.monitor_keys, monitor_index as usize);
        let sources = guard.sources.clone();
        let monitor_name = guard
            .monitor_names
            .get(monitor_index as usize)
            .cloned()
            .unwrap_or_else(|| format!("Display {}", monitor_index + 1));
        drop(guard);

        let binding = aura_core::state::monitor_binding(&key);
        let Some((target_id, dir)) = binding
            .iter()
            .find_map(|id| collection_dir(id).map(|dir| (id.clone(), dir)))
        else {
            push_action_status(
                &weak,
                format!(
                    "「{monitor_name}」还没有可用的合集文件夹，请先在右侧栏「屏幕 → 收藏合集」里分配"
                ),
            );
            return;
        };
        let label = aura_core::monitor_collections::collection_label(&target_id);
        let remote = target_id.starts_with(aura_core::monitor_collections::REMOTE_COLLECTION_PREFIX);

        if is_remote_url(&path) {
            // The full-size file only exists after the download; it lands in
            // the remote cache, which is exactly the collection we copy into.
            let ui_weak = weak.clone();
            let state_copy = state_collection.clone();
            let cache_copy = cache_collection.clone();
            let sources_copy = sources.clone();
            let target_label = label.clone();
            let error_weak = weak.clone();
            download_original_for_preview(
                cache_collection.clone(),
                path.to_string(),
                move |local| {
                    add_to_collection_folder(
                        ui_weak,
                        state_copy,
                        cache_copy,
                        sources_copy,
                        local,
                        target_id,
                        dir,
                        target_label,
                        remote,
                    );
                },
                move |error| {
                    push_action_status(&error_weak, format!("在线壁纸下载失败，未加入合集：{error}"));
                },
            );
            return;
        }

        let ui_weak = weak.clone();
        let state_copy = state_collection.clone();
        let cache_copy = cache_collection.clone();
        let source_path = PathBuf::from(path.as_str());
        thread::spawn(move || {
            add_to_collection_folder(
                ui_weak,
                state_copy,
                cache_copy,
                sources,
                source_path,
                target_id,
                dir,
                label,
                remote,
            );
        });
    });

    // Apply to every display. Each monitor gets its own `IDesktopWallpaper`
    // call, so different displays can keep different images by applying them
    // one after another. The picker window stays open so the user can keep
    // trying other images.
    let tx = tray_event_tx.clone();
    let state_apply = state.clone();
    let sources_apply = local_sources.clone();
    let cache_apply = cache.clone();
    let weak = ui.as_weak();
    ui.on_apply_to_selection(move |path| {
        let targets = match state_apply.lock() {
            Ok(guard) => guard
                .monitors
                .iter()
                .enumerate()
                .filter(|(_, selected)| **selected)
                .map(|(index, _)| index)
                .collect::<Vec<_>>(),
            Err(_) => Vec::new(),
        };

        if is_remote_url(&path) {
            let tx = tx.clone();
            let state = state_apply.clone();
            let targets = targets.clone();
            let weak = weak.clone();
            let status_weak = weak.clone();
            download_original_for_preview(
                cache_apply.clone(),
                path.to_string(),
                move |local| {
                    if targets.is_empty() {
                        let _ = tx.send(TrayEvent::ApplyWallpaper(local));
                    } else {
                        let keys = state
                            .lock()
                            .map(|guard| guard.monitor_keys.clone())
                            .unwrap_or_default();
                        for index in targets {
                            let key = monitor_key_at(&keys, index);
                            let _ = tx.send(TrayEvent::ApplyWallpaperToMonitor(local.clone(), key));
                        }
                    }
                    let state = state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            refresh_monitor_profiles(&ui, &state);
                        }
                    });
                },
                move |error| {
                    push_action_status(&status_weak, format!("在线壁纸下载失败，未应用：{error}"));
                },
            );
            return;
        }

        // Same optimistic record the single-display path makes: the ticked
        // displays get the image, so they follow its collection afterwards.
        if let Ok(guard) = state_apply.lock() {
            for target in &targets {
                record_for_displays(&guard, &sources_apply, &path, Some(*target));
            }
            if targets.is_empty() {
                record_for_displays(&guard, &sources_apply, &path, None);
            }
        }

        let path = PathBuf::from(path.as_str());
        if targets.is_empty() {
            let _ = tx.send(TrayEvent::ApplyWallpaper(path));
        } else {
            let keys = match state_apply.lock() {
                Ok(guard) => guard.monitor_keys.clone(),
                Err(_) => Vec::new(),
            };
            for index in targets {
                let key = monitor_key_at(&keys, index);
                let _ = tx.send(TrayEvent::ApplyWallpaperToMonitor(path.clone(), key));
            }
        }
        if let Some(ui) = weak.upgrade() {
            refresh_monitor_profiles(&ui, &state_apply);
        }
    });

    // Unbind a display from its collections (the history stays) and refresh
    // the strip; the main loop persists the change.
    let tx = tray_event_tx.clone();
    let state_unbind = state.clone();
    let weak = ui.as_weak();
    ui.on_unbind_monitor(move |index| {
        let key = state_unbind
            .lock()
            .ok()
            .map(|guard| monitor_key_at(&guard.monitor_keys, index as usize));
        let Some(key) = key else { return };
        aura_core::state::forget_monitor_collections(&key);
        let _ = tx.send(TrayEvent::ForgetMonitorCollections(key));
        if let Some(ui) = weak.upgrade() {
            refresh_monitor_profiles(&ui, &state_unbind);
        }
    });

    // Forget a display's remembered switches entirely. The profile itself
    // stays (empty), so the row keeps explaining how the memory works.
    let tx = tray_event_tx.clone();
    let state_history = state.clone();
    let weak = ui.as_weak();
    ui.on_clear_monitor_history(move |index| {
        let key = state_history
            .lock()
            .ok()
            .map(|guard| monitor_key_at(&guard.monitor_keys, index as usize));
        let Some(key) = key else { return };
        aura_core::state::clear_monitor_history(&key);
        let _ = tx.send(TrayEvent::ClearMonitorHistory(key));
        if let Some(ui) = weak.upgrade() {
            refresh_monitor_profiles(&ui, &state_history);
        }
    });

    // ---- collection multi-select, sorting and per-collection intervals ----
    let tx = tray_event_tx.clone();
    let state_collections = state.clone();
    let model_collections = model.clone();
    let weak = ui.as_weak();
    ui.on_toggle_collection(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut guard) = state_collections.lock() else { return };
        let Some(id) = guard
            .collection_views
            .get(index as usize)
            .map(|view| view.id.clone())
        else {
            return;
        };
        let was_selected =
            guard.active_collections.is_empty() || guard.active_collections.contains(&id);
        if guard.active_collections.is_empty() {
            guard.active_collections = guard
                .collection_views
                .iter()
                .map(|view| view.id.clone())
                .collect();
        }
        if was_selected {
            guard.active_collections.retain(|value| value != &id);
        } else {
            guard.active_collections.push(id);
        }
        aura_core::state::load_active_collections(&guard.active_collections);
        let collections = guard.active_collections.clone();
        push_collection_options(&ui, &guard, None);
        drop(guard);
        refresh_cells(&ui, &state_collections, &model_collections);
        let _ = tx.send(TrayEvent::SetActiveCollections(collections));
    });

    let tx = tray_event_tx.clone();
    let state_interval = state.clone();
    let weak = ui.as_weak();
    ui.on_set_collection_interval(move |index, secs| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut guard) = state_interval.lock() else { return };
        let Some((id, label, sort_index)) = guard
            .collection_views
            .get_mut(index as usize)
            .map(|view| {
                view.interval_secs = secs;
                (view.id.clone(), view.label.clone(), view.sort_index)
            })
        else {
            return;
        };
        if let Some(pref) = guard
            .collection_prefs
            .iter_mut()
            .find(|pref| pref.id == id)
        {
            pref.interval_secs = (secs > 0).then_some(secs as u64);
        } else {
            guard.collection_prefs.push(CollectionPref {
                id: id.clone(),
                label: label.clone(),
                interval_secs: (secs > 0).then_some(secs as u64),
                sort_index,
            });
        }
        aura_core::state::load_collection_prefs(&guard.collection_prefs);
        push_collection_options(&ui, &guard, None);
        drop(guard);
        let _ = tx.send(TrayEvent::SetCollectionPref {
            id,
            label,
            interval_secs: (secs > 0).then_some(secs as u64),
            sort_index: None,
        });
    });

    let tx = tray_event_tx.clone();
    let state_sort = state.clone();
    let weak = ui.as_weak();
    ui.on_collection_sort_changed(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        if let Ok(mut guard) = state_sort.lock() {
            guard.collection_sort = index;
            aura_core::state::load_collection_sort_index(index);
            sort_collection_views(&mut guard);
            push_collection_options(&ui, &guard, None);
        }
        let _ = tx.send(TrayEvent::SetCollectionSort(index));
    });

    let tx = tray_event_tx.clone();
    let state_all = state.clone();
    let model_all = model.clone();
    let weak = ui.as_weak();
    ui.on_select_all_collections(move |all| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(mut guard) = state_all.lock() else { return };
        guard.active_collections = if all {
            guard
                .collection_views
                .iter()
                .map(|view| view.id.clone())
                .collect()
        } else {
            Vec::new()
        };
        aura_core::state::load_active_collections(&guard.active_collections);
        let collections = guard.active_collections.clone();
        push_collection_options(&ui, &guard, None);
        drop(guard);
        refresh_cells(&ui, &state_all, &model_all);
        let _ = tx.send(TrayEvent::SetActiveCollections(collections));
    });

    // ---- per-display editor: colour, interval, collection bindings ----
    let state_edit = state.clone();
    let weak = ui.as_weak();
    ui.on_edit_monitor(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_editing_monitor(index);
        ui.set_monitor_editor_open(true);
        if let Ok(guard) = state_edit.lock() {
            push_collection_options(&ui, &guard, Some(index as usize));
        }
    });

    let state_close = state.clone();
    let weak = ui.as_weak();
    ui.on_close_monitor_editor(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_monitor_editor_open(false);
        ui.set_editing_monitor(-1);
        if let Ok(guard) = state_close.lock() {
            push_collection_options(&ui, &guard, None);
        }
    });

    let tx = tray_event_tx.clone();
    let state_bind = state.clone();
    let weak = ui.as_weak();
    ui.on_toggle_monitor_collection(move |monitor_index, option_index| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(guard) = state_bind.lock() else { return };
        let key = monitor_key_at(&guard.monitor_keys, monitor_index as usize);
        let name = guard
            .monitor_names
            .get(monitor_index as usize)
            .cloned()
            .unwrap_or_default();
        let Some(id) = guard
            .collection_views
            .get(option_index as usize)
            .map(|view| view.id.clone())
        else {
            return;
        };
        let mut bindings = aura_core::state::monitor_binding(&key);
        if bindings.contains(&id) {
            bindings.retain(|value| value != &id);
        } else {
            bindings.insert(0, id);
            bindings.truncate(aura_core::state::MAX_MONITOR_COLLECTIONS);
        }
        aura_core::state::set_monitor_collections(&key, &name, bindings.clone());
        push_collection_options(&ui, &guard, Some(monitor_index as usize));
        drop(guard);
        refresh_monitor_profiles(&ui, &state_bind);
        let _ = tx.send(TrayEvent::SetMonitorCollections(key, bindings));
    });

    let tx = tray_event_tx.clone();
    let state_color = state.clone();
    let weak = ui.as_weak();
    ui.on_set_monitor_color(move |index, color: Color| {
        let Some(ui) = weak.upgrade() else { return };
        let key = state_color
            .lock()
            .ok()
            .map(|guard| monitor_key_at(&guard.monitor_keys, index as usize));
        let Some(key) = key else { return };
        let hex = color_to_hex(color);
        aura_core::state::set_monitor_color(&key, &key, hex.clone());
        refresh_monitor_profiles(&ui, &state_color);
        let _ = tx.send(TrayEvent::SetMonitorColor(key, hex));
    });

    let tx = tray_event_tx.clone();
    let state_monitor_interval = state.clone();
    let weak = ui.as_weak();
    ui.on_set_monitor_interval(move |index, secs| {
        let Some(ui) = weak.upgrade() else { return };
        let key = state_monitor_interval
            .lock()
            .ok()
            .map(|guard| monitor_key_at(&guard.monitor_keys, index as usize));
        let Some(key) = key else { return };
        let secs = (secs > 0).then_some(secs as u64);
        aura_core::state::set_monitor_interval(&key, &key, secs);
        refresh_monitor_profiles(&ui, &state_monitor_interval);
        let _ = tx.send(TrayEvent::SetMonitorInterval(key, secs));
    });

    // Drag-and-drop plumbing for re-ordering the display chips. The drag
    // payload is the dragged chip's label (the display name); the drop target
    // hands it back together with its own chip index.
    ui.on_to_transfer(move |text| DataTransfer::from(text));
    ui.on_text_of(move |data| data.plain_text().unwrap_or_default());
    ui.on_accepts_drop(move |data| data.has_plain_text());

    let tx = tray_event_tx.clone();
    let state_reorder = state.clone();
    let weak = ui.as_weak();
    ui.on_reorder_monitor(move |dragged, to| {
        let dragged = dragged.to_string();
        let Some(order) = state_reorder
            .lock()
            .ok()
            .and_then(|mut guard| {
                let from = guard.monitor_names.iter().position(|name| *name == dragged)?;
                let to = to.max(0) as usize;
                if from == to || guard.monitor_names.is_empty() {
                    return None;
                }

                // Splice names, stable ids and tick state as one unit so a
                // chip keeps its binding and its selection while moving.
                let name = guard.monitor_names.remove(from);
                let key = guard.monitor_keys.remove(from);
                let selected = guard.monitors.remove(from);
                let to = to.min(guard.monitor_names.len());
                guard.monitor_names.insert(to, name);
                guard.monitor_keys.insert(to, key);
                guard.monitors.insert(to, selected);
                Some(guard.monitor_names.clone())
            })
        else {
            return;
        };

        // Mirror the order into the process-global before the event lands in
        // the main loop, so a re-opened picker agrees with this one right away.
        aura_core::state::load_monitor_order(&order);
        let _ = tx.send(TrayEvent::ReorderMonitors(order));
        if let Some(ui) = weak.upgrade() {
            if let Ok(guard) = state_reorder.lock() {
                push_monitors(&ui, &guard);
            }
            refresh_monitor_profiles(&ui, &state_reorder);
        }
    });

    // Drag-and-drop re-ordering of the wallpaper cards. Dropping a card onto
    // another moves it there and switches the grid to the dragged order; the
    // main loop persists the order so the next open starts from it.
    let tx = tray_event_tx.clone();
    let state_cells_reorder = state.clone();
    let model_cells_reorder = model.clone();
    let weak = ui.as_weak();
    ui.on_reorder_wallpaper(move |dragged, to_row| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let changed = match state_cells_reorder.lock() {
            Ok(mut guard) => {
                apply_manual_reorder(&mut guard, dragged.as_str(), to_row.max(0) as usize)
            }
            Err(_) => false,
        };
        if !changed {
            return;
        }
        let order = state_cells_reorder
            .lock()
            .map(|guard| guard.manual_order.clone())
            .unwrap_or_default();
        aura_core::state::load_wallpaper_order(&order);
        let _ = tx.send(TrayEvent::ReorderWallpapers(order));
        ui.set_sort_index(MANUAL_SORT_INDEX);
        refresh_cells(&ui, &state_cells_reorder, &model_cells_reorder);
    });

    // Favorite toggle: forward to the main loop (which persists it) and
    // refresh the grid's favorite markers locally.
    let tx = tray_event_tx.clone();
    let state_favorite = state.clone();
    let model_favorite = model.clone();
    let weak = ui.as_weak();
    ui.on_add_favorite(move |path| {
        let key = path.to_string();
        {
            match state_favorite.lock() {
                Ok(mut guard) => {
                    if !guard.favorites.remove(&key) {
                        guard.favorites.insert(key.clone());
                    }
                }
                Err(_) => return,
            }
        }
        // A preview has no local file yet: keep the star local to this
        // browsing session instead of persisting a URL as a favorite.
        if !is_remote_url(&key) {
            let _ = tx.send(TrayEvent::AddFavorite(PathBuf::from(key)));
        }
        if let Some(ui) = weak.upgrade() {
            refresh_cells(&ui, &state_favorite, &model_favorite);
        }
    });

    // Delete: drop the wallpaper from the running pool (main loop also removes
    // it from the rotation/favorites and deletes the cache file) and from this
    // window's own grid immediately.
    let tx_delete = tray_event_tx.clone();
    let state_delete = state.clone();
    let model_delete = model.clone();
    let weak = ui.as_weak();
    ui.on_confirm_delete(move |path| {
        let key = path.to_string();
        let remote = is_remote_url(&key);
        if let Ok(mut guard) = state_delete.lock() {
            guard.entries.retain(|entry| entry.path != key);
            guard.favorites.remove(&key);
            // A deleted browse result must never come back: record its compact
            // key in the cross-launch browse memory the fetch dedupes against.
            // (The key is normally recorded when the image is shown, but an
            // explicit entry here also covers rows shown before the memory
            // existed.)
            if remote {
                guard.remote_seen.insert(remote_seen_key(&key));
                save_browse_memory(
                    &guard.browse_memory_path,
                    &guard.remote_seen,
                    &guard.remote_cursors,
                );
            }
        }
        // A preview has no cache file yet, but the daemon's background source
        // refresh could still download the URL later, so block the cache key it
        // would get. Doing it here covers a fetch running in this process, and
        // the event makes the daemon persist the same key in state.json (the
        // blocklist survives upgrades because it lives in the user data dir).
        if remote {
            aura_core::state::block_cache_key(&aura_core::sources::rss::hash_image_url(&key));
            // The main loop blocks the same key again (a no-op) and persists
            // the snapshot; for a URL it skips all file operations.
            let _ = tx_delete.send(TrayEvent::RemoveWallpaper(PathBuf::from(&key)));
            if let Some(ui) = weak.upgrade() {
                ui.set_blocked_count(aura_core::state::block_snapshot().len() as i32);
                ui.set_confirm_visible(false);
                refresh_cells(&ui, &state_delete, &model_delete);
            }
            return;
        }
        // Block the cache key right here, before the main loop even sees the
        // event: a fetch running in parallel must not re-download it, and the
        // settings row can then show the honest count. The main loop inserts
        // the same key again, which is a no-op, and persists it.
        if let Some(cache_key) = aura_core::state::cache_key_of(std::path::Path::new(&key)) {
            aura_core::state::block_cache_key(&cache_key);
            if let Some(ui) = weak.upgrade() {
                ui.set_blocked_count(aura_core::state::block_snapshot().len() as i32);
            }
        }
        let _ = tx_delete.send(TrayEvent::RemoveWallpaper(PathBuf::from(key)));
        if let Some(ui) = weak.upgrade() {
            ui.set_confirm_visible(false);
            refresh_cells(&ui, &state_delete, &model_delete);
        }
    });

    let state_toggle = state.clone();
    let weak = ui.as_weak();
    ui.on_toggle_monitor(move |index| {
        if let Ok(mut guard) = state_toggle.lock() {
            let index = index as usize;
            if index < guard.monitors.len() {
                guard.monitors[index] = !guard.monitors[index];
            }
            if let Some(ui) = weak.upgrade() {
                push_monitors(&ui, &guard);
            }
        }
    });

    let state_select = state.clone();
    let weak = ui.as_weak();
    ui.on_select_all_monitors(move |select| {
        if let Ok(mut guard) = state_select.lock() {
            for selected in guard.monitors.iter_mut() {
                *selected = select;
            }
            if let Some(ui) = weak.upgrade() {
                push_monitors(&ui, &guard);
            }
        }
    });

    let state_search = state.clone();
    let model_search = model.clone();
    let weak = ui.as_weak();
    ui.on_search_changed(move |text| {
        if let Ok(mut guard) = state_search.lock() {
            guard.filter.search = text.to_string();
        }
        if let Some(ui) = weak.upgrade() {
            refresh_cells(&ui, &state_search, &model_search);
        }
    });

    let state_fav_filter = state.clone();
    let model_fav_filter = model.clone();
    let weak = ui.as_weak();
    ui.on_favorites_toggled(move |enabled| {
        if let Ok(mut guard) = state_fav_filter.lock() {
            guard.filter.favorites_only = enabled;
        }
        if let Some(ui) = weak.upgrade() {
            refresh_cells(&ui, &state_fav_filter, &model_fav_filter);
        }
    });

    let state_source = state.clone();
    let model_source = model.clone();
    let weak = ui.as_weak();
    ui.on_source_changed(move |index| {
        if let Ok(mut guard) = state_source.lock() {
            guard.filter.source_index = index;
        }
        if let Some(ui) = weak.upgrade() {
            refresh_cells(&ui, &state_source, &model_source);
        }
    });

    let state_resolution = state.clone();
    let model_resolution = model.clone();
    let weak = ui.as_weak();
    ui.on_min_resolution_changed(move |index| {
        if let Ok(mut guard) = state_resolution.lock() {
            guard.filter.min_height = match index {
                1 => 1080,
                2 => 1440,
                3 => 2160,
                _ => 0,
            };
        }
        if let Some(ui) = weak.upgrade() {
            refresh_cells(&ui, &state_resolution, &model_resolution);
        }
    });

    let state_sort = state.clone();
    let model_sort = model.clone();
    let weak = ui.as_weak();
    ui.on_sort_changed(move |index| {
        if let Ok(mut guard) = state_sort.lock() {
            guard.filter.sort_index = index;
        }
        if let Some(ui) = weak.upgrade() {
            refresh_cells(&ui, &state_sort, &model_sort);
        }
    });

    // Re-scan cache + local sources without touching the running rotation.
    let weak = ui.as_weak();
    let state_refresh = state.clone();
    let cache_refresh = cache.clone();
    let sources_refresh = local_sources.clone();
    ui.on_refresh_requested(move || {
        spawn_scan(
            weak.clone(),
            state_refresh.clone(),
            cache_refresh.clone(),
            sources_refresh.clone(),
        );
    });

    // "下一张" button: the tray menu no longer carries a next-background item,
    // so the picker tab offers it directly. The main loop performs the actual
    // rotation advance; the window stays open.
    let tx_next = tray_event_tx.clone();
    ui.on_next_background(move || {
        let _ = tx_next.send(TrayEvent::NextWallpaper);
    });

    ui.on_open_in_folder(|path| {
        if let Err(error) = reveal_in_file_manager(Path::new(path.as_str())) {
            warn!(error = %error, path = path.as_str(), "failed to reveal wallpaper");
        }
    });

    let weak = ui.as_weak();
    ui.on_close_window(move || {
        release_hidden_window_memory();
        if let Some(ui) = weak.upgrade() {
            let _ = ui.hide();
        }
    });

    let weak = ui.as_weak();
    let state_fetch = state.clone();
    let cache_fetch = cache.clone();
    let state_browse = state_fetch.clone();
    let weak_browse = weak.clone();
    let default_wallhaven_browse = default_wallhaven.clone();
    ui.on_browse_requested(
        move |query, count, sorting, order, top_range, atleast, colors| {
            let Ok(guard) = state_browse.lock() else {
                return;
            };
            let request = build_fetch_request(
                &default_wallhaven_browse,
                &guard.fetch_filters,
                PanelSelection {
                    query: query.to_string(),
                    count,
                    sorting,
                    order,
                    top_range,
                    atleast,
                    colors,
                },
            );
            drop(guard);
            let url = match wallhaven_search_page(&request) {
                Ok(url) => url,
                Err(error) => {
                    warn!(error = %error, "failed to build the wallhaven search page url");
                    return;
                }
            };
            if let Some(ui) = weak_browse.upgrade() {
                ui.set_fetch_status(format!("已在浏览器打开：{url}").into());
            }
            if let Err(error) = open_link(&url) {
                warn!(error = %error, url = url.as_str(), "failed to open the wallhaven search page");
            }
        },
    );

    ui.on_fetch_requested(
        move |query, count, sorting, order, top_range, atleast, colors| {
            let Ok(guard) = state_fetch.lock() else {
                return;
            };
            let request = build_fetch_request(
                &default_wallhaven,
                &guard.fetch_filters,
                PanelSelection {
                    query: query.to_string(),
                    count,
                    sorting,
                    order,
                    top_range,
                    atleast,
                    colors,
                },
            );
            drop(guard);
            spawn_fetch(
                weak.clone(),
                state_fetch.clone(),
                cache_fetch.clone(),
                request,
            );
        },
    );

    // A hidden window cancels its scan; when it comes back, run a fresh
    // (indexed/warm) pass so wallpapers fetched in the meantime show up.
    {
        let weak = ui.as_weak();
        let state = state.clone();
        let cache = cache.clone();
        let local_sources = local_sources.clone();
        if let Ok(mut guard) = REFRESH_ON_SHOW.lock() {
            let state = state.clone();
            *guard = Some(Box::new(move || {
                // Preview-only online results belong to the previous browsing
                // session; that session ended when the window was hidden. If
                // the user downloaded one meanwhile it is a real cache entry
                // now, so drop the URL-backed duplicates before rescanning.
                if let Ok(mut guard) = state.lock() {
                    guard.entries.retain(|entry| entry.preview_url.is_none());
                }
                // The daemon keeps rotating while the window is hidden, so the
                // "currently shown" map is stale; refresh it before the grid
                // re-derives its order around the pinned wallpaper.
                if let Some(ui) = weak.upgrade() {
                    refresh_monitor_profiles(&ui, &state);
                }
                if SCAN_RUNNING.load(AtomicOrdering::SeqCst) {
                    return;
                }
                spawn_scan(
                    weak.clone(),
                    state.clone(),
                    cache.clone(),
                    local_sources.clone(),
                );
            }));
        }
    }

    // The daemon pushes the authoritative per-display profiles whenever it
    // persists (rotation, manual apply, binding edits, delete). Apply them on
    // the UI thread so the coloured frame and the pinned-to-front cards track
    // what is actually on screen even while the window stays open.
    {
        let weak = ui.as_weak();
        let state = state.clone();
        if let Ok(mut guard) = PROFILES_PUSHED.lock() {
            *guard = Some(Box::new(move || {
                if let Some(ui) = weak.upgrade() {
                    refresh_monitor_profiles(&ui, &state);
                }
            }));
        }
    }

    spawn_scan(
        ui.as_weak(),
        state.clone(),
        cache.clone(),
        local_sources.clone(),
    );
}

/// Called after the resident window is shown again. Re-runs the picker scan
/// unless one is already in flight.
pub(crate) fn refresh_on_show() {
    SCAN_PAUSED.store(false, AtomicOrdering::SeqCst);
    if let Ok(guard) = REFRESH_ON_SHOW.lock() {
        if let Some(refresh) = guard.as_ref() {
            // The closure only starts a scan and never takes this lock again.
            refresh();
        }
    }
}

/// Apply the daemon's authoritative monitor profiles, pushed over IPC.
///
/// Runs on the socket thread: the process globals can be replaced there, but
/// the grid's frames are Slint state and must be refreshed on the UI thread.
pub(crate) fn apply_pushed_monitor_profiles(profiles: Vec<aura_core::state::MonitorProfile>) {
    let _ = slint::invoke_from_event_loop(move || {
        aura_core::state::load_monitor_profiles(&profiles);
        if let Ok(guard) = PROFILES_PUSHED.lock() {
            if let Some(refresh) = guard.as_ref() {
                refresh();
            }
        }
    });
}

/// Drop the decoded preview bitmaps while the window is hidden. The process
/// now stays resident, so unlike the old close path this keeps the grid's
/// metadata and row model alive: reopening is instant and `row_data` re-decodes
/// the visible thumbnails from their PNGs on demand.
pub(crate) fn release_hidden_window_memory() {
    // Cancel any in-flight scan: its workers check this generation between
    // images and exit instead of decoding the whole library unseen.
    SCAN_PAUSED.store(true, AtomicOrdering::SeqCst);
    SCAN_GENERATION.fetch_add(1, AtomicOrdering::SeqCst);
    SCAN_RUNNING.store(false, AtomicOrdering::SeqCst);
    THUMB_CACHE.with(|cache| cache.borrow_mut().clear());
    THUMB_CACHE_ORDER.with(|order| order.borrow_mut().clear());
}

/// Mirror the four multi-select filter groups of the fetch panel into the UI.
fn push_fetch_filters(ui: &AuraWindow, filters: &FetchFilters) {
    for (index, group) in [
        FetchGroup::Categories,
        FetchGroup::Purity,
        FetchGroup::Ratios,
        FetchGroup::Formats,
    ]
    .into_iter()
    .enumerate()
    {
        let chips: Vec<FilterOption> = filters
            .group(group)
            .iter()
            .map(|option| FilterOption {
                name: SharedString::from(option.label),
                selected: option.selected,
            })
            .collect();
        let model: ModelRc<FilterOption> = std::rc::Rc::new(VecModel::from(chips)).into();
        match index {
            0 => ui.set_fetch_categories(model),
            1 => ui.set_fetch_purities(model),
            2 => ui.set_fetch_ratios(model),
            _ => ui.set_fetch_formats(model),
        }
    }
}

/// Mirror the monitor selection into the UI model.
fn push_monitors(ui: &AuraWindow, state: &PickerState) {
    let chips: Vec<MonitorChip> = state
        .monitor_names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            // The context menu's "加入 … 的合集" copies into the folder of the
            // collection this display used most recently.
            let binding =
                aura_core::state::monitor_binding(&monitor_key_at(&state.monitor_keys, index));
            let collection = binding.iter().find(|id| collection_dir(id).is_some());
            MonitorChip {
                name: SharedString::from(name.as_str()),
                selected: state.monitors.get(index).copied().unwrap_or(false),
                monitor_color: parse_color(
                    state
                        .monitor_colors
                        .get(index)
                        .map(String::as_str)
                        .unwrap_or_else(|| aura_core::state::default_monitor_color(index)),
                ),
                interval_secs: state
                    .monitor_intervals
                    .get(index)
                    .copied()
                    .flatten()
                    .unwrap_or(0) as i32,
                has_collection: collection.is_some(),
                collection_label: SharedString::from(
                    collection
                        .map(|id| aura_core::monitor_collections::collection_label(id))
                        .unwrap_or_default(),
                ),
            }
        })
        .collect();
    let selected = state.monitors.iter().filter(|value| **value).count() as i32;
    let model: ModelRc<MonitorChip> = std::rc::Rc::new(VecModel::from(chips)).into();
    ui.set_monitors(model);
    ui.set_selected_monitor_count(selected);
    ui.set_monitor_chip_width(monitor_chip_width(&state.monitor_names));
}

/// The collection an entry belongs to. Online preview rows only carry their
/// thumbnail on disk, so their id comes from the thumbnail's cache directory.
fn entry_collection_id(entry: &PickerEntry, sources: &[SourceConfig]) -> String {
    if let Some(id) = &entry.collection_id {
        return id.clone();
    }
    let path = if entry.preview_url.is_some() {
        Path::new(entry.thumb_path.as_str())
            .parent()
            .unwrap_or_else(|| Path::new(""))
    } else {
        Path::new(entry.path.as_str())
    };
    aura_core::monitor_collections::collection_id_for_path(path, sources)
}

/// Derive the selectable collection list from the wallpapers currently in the
/// library, keeping user labels and intervals from the saved preferences.
fn rebuild_collection_views(state: &mut PickerState) {
    let mut counts: HashMap<String, (usize, u64)> = HashMap::new();
    for entry in &state.entries {
        let id = entry_collection_id(entry, &state.sources);
        let slot = counts.entry(id).or_insert((0, 0));
        slot.0 += 1;
        slot.1 = slot.1.max(entry.modified);
    }
    state.collection_views = counts
        .into_iter()
        .map(|(id, (count, recent))| {
            let pref = state.collection_prefs.iter().find(|pref| pref.id == id);
            let label = pref
                .and_then(|pref| (!pref.label.is_empty()).then(|| pref.label.clone()))
                .unwrap_or_else(|| aura_core::monitor_collections::collection_label(&id));
            CollectionView {
                id,
                label,
                count,
                recent,
                interval_secs: pref.and_then(|pref| pref.interval_secs).unwrap_or(0) as i32,
                sort_index: pref.and_then(|pref| pref.sort_index),
            }
        })
        .collect();
    sort_collection_views(state);
}

fn sort_collection_views(state: &mut PickerState) {
    match state.collection_sort {
        1 => state.collection_views.sort_by(|a, b| {
            b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label))
        }),
        2 => state.collection_views.sort_by(|a, b| {
            b.recent.cmp(&a.recent).then_with(|| a.label.cmp(&b.label))
        }),
        _ => state
            .collection_views
            .sort_by(|a, b| a.label.cmp(&b.label)),
    }
}

/// Mirror the discovered collections into the picker. `for_monitor` switches
/// the checkboxes from "which collections are shown" to "which collections
/// this display follows" while the per-display editor is open.
fn push_collection_options(ui: &AuraWindow, state: &PickerState, for_monitor: Option<usize>) {
    let bindings = for_monitor.map(|index| {
        aura_core::state::monitor_binding(&monitor_key_at(&state.monitor_keys, index))
    });
    let options: Vec<CollectionOption> = state
        .collection_views
        .iter()
        .map(|view| CollectionOption {
            id: SharedString::from(view.id.as_str()),
            label: SharedString::from(view.label.as_str()),
            count: view.count as i32,
            selected: match &bindings {
                Some(bound) => bound.contains(&view.id),
                None => {
                    state.active_collections.is_empty()
                        || state.active_collections.contains(&view.id)
                }
            },
            interval_secs: view.interval_secs,
        })
        .collect();
    ui.set_collection_options(ModelRc::from(Rc::new(VecModel::from(options))));
    ui.set_collection_sort_index(state.collection_sort);
}

fn color_to_hex(color: Color) -> String {
    format!("#{:06x}", color.as_argb_encoded() & 0x00ff_ffff)
}

/// Show a daemon action result on the UI thread, from any worker thread.
fn push_action_status(weak: &slint::Weak<AuraWindow>, text: String) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_action_status(SharedString::from(text.as_str()));
        }
    });
}

/// Stable key of display `index`, matching what the main loop records under.
fn monitor_key_at(monitor_keys: &[String], index: usize) -> String {
    monitor_keys.get(index).cloned().unwrap_or_else(|| {
        if monitor_keys.is_empty() && index == 0 {
            // The backend could not enumerate displays: the main loop files
            // every display under this one shared identity.
            "default".to_string()
        } else {
            format!("index-{index}")
        }
    })
}

/// Record a manual apply for the displays that are about to receive `path`
/// (one display, or every display when `only` is `None`).
///
/// The picker records the click optimistically so the collection strip updates
/// immediately; the main loop repeats the record after the wallpaper is really
/// applied, and identical records collapse into one.
fn record_for_displays(
    state: &PickerState,
    sources: &[SourceConfig],
    path: &str,
    only: Option<usize>,
) {
    let collection = aura_core::monitor_collections::collection_id_for_path(Path::new(path), sources);
    let display_count = state.monitor_names.len().max(1);
    let targets: Vec<usize> = match only {
        Some(index) => vec![index],
        None => (0..display_count).collect(),
    };
    for index in targets {
        let key = monitor_key_at(&state.monitor_keys, index);
        let name = state
            .monitor_names
            .get(index)
            .cloned()
            .unwrap_or_else(|| format!("Display {}", index + 1));
        aura_core::state::record_monitor_apply(&key, &name, path, Some(collection.clone()));
    }
}

/// Folder a collection id maps to, when a wallpaper can be copied into it.
/// Single-file collections (`file:`) have no destination folder.
fn collection_dir(id: &str) -> Option<PathBuf> {
    use aura_core::monitor_collections::{DIR_COLLECTION_PREFIX, REMOTE_COLLECTION_PREFIX};
    id.strip_prefix(DIR_COLLECTION_PREFIX)
        .or_else(|| id.strip_prefix(REMOTE_COLLECTION_PREFIX))
        .map(PathBuf::from)
}

/// Copy `source` into `dir` under a fresh name.
///
/// Remote cache entries must keep the 64-hex stem convention: the collection
/// of a cache file is recognised by that stem, so a plain name would file the
/// copy under an ordinary directory and drop it out of the online collection.
fn copy_wallpaper_into(source: &Path, dir: &Path, remote: bool) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let extension = source
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("jpg");
    if remote {
        let seed = format!(
            "{}:{}",
            source.display(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        );
        let mut hash = blake3::hash(seed.as_bytes()).to_hex().to_string();
        let mut candidate = dir.join(format!("{hash}.{extension}"));
        let mut counter = 2;
        while candidate.exists() {
            hash = blake3::hash(format!("{seed}:{counter}").as_bytes())
                .to_hex()
                .to_string();
            candidate = dir.join(format!("{hash}.{extension}"));
            counter += 1;
        }
        std::fs::copy(source, &candidate)?;
        return Ok(candidate);
    }

    let stem = source
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("wallpaper");
    let mut candidate = dir.join(format!("{stem}.{extension}"));
    let mut counter = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{stem} ({counter}).{extension}"));
        counter += 1;
    }
    std::fs::copy(source, &candidate)?;
    Ok(candidate)
}

/// Copy a wallpaper into a display's collection folder, then rescan the grid
/// so the copy appears immediately. Runs on a worker thread: the copy can be
/// large and must not stall the picker.
fn add_to_collection_folder(
    ui_weak: slint::Weak<AuraWindow>,
    state: Arc<Mutex<PickerState>>,
    cache: Arc<CacheManager>,
    sources: Vec<SourceConfig>,
    source: PathBuf,
    target_id: String,
    dir: PathBuf,
    label: String,
    remote: bool,
) {
    if !source.is_file() {
        push_action_status(
            &ui_weak,
            format!("找不到要加入合集的图片文件：{}", source.display()),
        );
        return;
    }
    if aura_core::monitor_collections::collection_id_for_path(&source, &sources) == target_id {
        push_action_status(&ui_weak, format!("这张壁纸已属于「{label}」合集"));
    } else {
        match copy_wallpaper_into(&source, &dir, remote) {
            Ok(dest) => {
                let name = dest
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_default();
                push_action_status(&ui_weak, format!("已加入「{label}」合集：{name}"));
            }
            Err(error) => {
                push_action_status(&ui_weak, format!("加入「{label}」合集失败：{error}"));
                return;
            }
        }
    }

    let scan_ui = ui_weak.clone();
    let scan_state = state.clone();
    let scan_cache = cache.clone();
    let scan_sources = sources;
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = scan_ui.upgrade() {
            spawn_scan(ui.as_weak(), scan_state, scan_cache, scan_sources);
        }
    });
}

/// Rebuild the per-display strip, identity colours and the wallpaper colour
/// map from the process-global profiles.
fn refresh_monitor_profiles(ui: &AuraWindow, state: &Arc<Mutex<PickerState>>) {
    let Ok(mut guard) = state.lock() else {
        return;
    };
    let profiles = aura_core::state::monitor_profiles_snapshot();
    let display_count = guard.monitor_names.len();

    guard.monitor_colors = (0..display_count)
        .map(|index| {
            let key = monitor_key_at(&guard.monitor_keys, index);
            profiles
                .iter()
                .find(|profile| profile.monitor_key == key)
                .map(|profile| profile.color.clone())
                .filter(|color| !color.is_empty())
                .unwrap_or_else(|| aura_core::state::default_monitor_color(index).to_string())
        })
        .collect();
    guard.monitor_intervals = (0..display_count)
        .map(|index| {
            let key = monitor_key_at(&guard.monitor_keys, index);
            profiles
                .iter()
                .find(|profile| profile.monitor_key == key)
                .and_then(|profile| profile.interval_secs)
        })
        .collect();

    // The newest remembered wallpaper of each display is the one currently on
    // screen; map it to the display colour for the card frame.
    let mut current: HashMap<String, (String, String)> = HashMap::new();
    for index in 0..display_count {
        let key = monitor_key_at(&guard.monitor_keys, index);
        let Some(profile) = profiles.iter().find(|profile| profile.monitor_key == key) else {
            continue;
        };
        let color = guard
            .monitor_colors
            .get(index)
            .cloned()
            .unwrap_or_else(|| aura_core::state::default_monitor_color(index).to_string());
        let name = guard
            .monitor_names
            .get(index)
            .cloned()
            .unwrap_or_else(|| profile.monitor_name.clone());
        if let Some(path) = &profile.current_wallpaper {
            current.insert(path.clone(), (color, name));
        }
    }
    guard.monitor_apply = current;

    // The current wallpaper(s) are pinned first, so a change of display
    // profile (or a newly applied wallpaper) must re-derive the visible grid.
    rebuild_visible(&mut guard);

    let rows: Vec<MonitorProfileRow> = guard
        .monitor_names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let key = monitor_key_at(&guard.monitor_keys, index);
            let profile = profiles
                .iter()
                .find(|profile| profile.monitor_key == key);
            let collections = profile
                .map(|profile| profile.collections.as_slice())
                .unwrap_or(&[]);
            let history_count = profile.map(|profile| profile.history.len()).unwrap_or(0);
            let color = guard
                .monitor_colors
                .get(index)
                .cloned()
                .unwrap_or_default();
            let interval = guard
                .monitor_intervals
                .get(index)
                .copied()
                .flatten()
                .unwrap_or(0);

            let mut labels: Vec<String> = Vec::new();
            for id in collections {
                let label = aura_core::monitor_collections::collection_label(id);
                if !labels.contains(&label) {
                    labels.push(label);
                }
            }
            let shown: Vec<String> = labels.iter().take(4).cloned().collect();
            let mut listing = shown.join("、");
            if labels.len() > 4 {
                listing.push_str(&format!(" 等{}个", labels.len()));
            }

            // Keep the assignment itself on the front line. Interval and
            // history are secondary, so they go on their own muted line.
            let interval_text = if interval > 0 {
                format!("间隔 {interval}s")
            } else {
                "间隔跟随全局".to_string()
            };
            let status = if history_count > 0 {
                format!("{interval_text} · 手动更换 {history_count} 次")
            } else {
                format!("{interval_text} · 无手动记录")
            };

            MonitorProfileRow {
                name: SharedString::from(name.as_str()),
                collections: SharedString::from(listing.as_str()),
                status: SharedString::from(status.as_str()),
                bound: !collections.is_empty(),
                has_history: history_count > 0,
                color: parse_color(&color),
            }
        })
        .collect();

    push_monitors(ui, &guard);
    notify_grid_reset(ui);
    let model: ModelRc<MonitorProfileRow> = std::rc::Rc::new(VecModel::from(rows)).into();
    ui.set_monitor_profiles(model);
}

/// Width for the display chips in the picker footer.
///
/// The backend reports real display names now, and their length varies a lot
/// (`P27QBD-RG` versus `显示器 2`). Slint cannot measure text from here, so each
/// label is measured conservatively — CJK glyphs occupy a full 12px cell,
/// everything else roughly half — and the widest one sets a shared width so the
/// row stays visually aligned.
fn monitor_chip_width(names: &[String]) -> f32 {
    const MIN_WIDTH: f32 = 96.0;
    const PADDING: f32 = 30.0;

    names
        .iter()
        .map(|name| {
            let text: f32 = name
                .chars()
                .map(|character| if character.is_ascii() { 6.8 } else { 12.0 })
                .sum();
            text + PADDING
        })
        .fold(MIN_WIDTH, f32::max)
}

/// Probe every known wallpaper on a small pool of worker threads and stream the
/// results into the grid in small batches.
///
/// Loading is tiered by IO cost so the perceived open time stays short:
/// - **Tier 0 (indexed)**: the persisted scan index still matches the file's
///   mtime and size, so the worker skips the source file entirely — a thumb
///   PNG decode and nothing else. This is the common re-open case and it is
///   what keeps the grid fast.
/// - **Tier 1 (warm)**: the 320px thumbnail PNG already sits in the temp dir,
///   so probing is one source header read plus a small PNG decode. Local warm
///   thumbs come first, then remote warm.
/// - **Tier 2 (cold)**: no thumbnail yet, so the worker has to open the full
///   source image, resize it, and write a PNG. These stream in afterwards.
///
/// A `PARTIAL_FLUSH` timeout flushes half-full batches, so a slow cold probe
/// never holds back the next ready warm result.
fn spawn_scan(
    ui_weak: slint::Weak<AuraWindow>,
    state: Arc<Mutex<PickerState>>,
    cache: Arc<CacheManager>,
    local_sources: Vec<SourceConfig>,
) {
    if SCAN_PAUSED.load(AtomicOrdering::SeqCst) {
        return;
    }
    let generation = SCAN_GENERATION.fetch_add(1, AtomicOrdering::SeqCst) + 1;
    SCAN_RUNNING.store(true, AtomicOrdering::SeqCst);

    let ui_loading = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_loading.upgrade() {
            ui.set_loading(true);
        }
    });

    // Orchestration lives on its own thread so neither the walkdir scan nor
    // the thumbnail pool can stall the picker's Slint event loop.
    thread::spawn(move || {
        // Let the freshly shown window paint before the workers start hammering
        // the disk/CPU.
        thread::sleep(Duration::from_millis(120));
        if SCAN_PAUSED.load(AtomicOrdering::SeqCst)
            || SCAN_GENERATION.load(AtomicOrdering::SeqCst) != generation
        {
            return;
        }
        ensure_thumb_dir();
        prune_stale_thumbs();

        // Enumerate local and remote in parallel — a slow local disk walk
        // should not delay reading the remote cache directory listing.
        let cache_list = cache.clone();
        let remote_handle = thread::spawn(move || -> Vec<PathBuf> {
            match cache_list.list_remote_images() {
                Ok(images) => images,
                Err(error) => {
                    warn!(error = %error, "failed to list remote cache images");
                    Vec::new()
                }
            }
        });
        let local_paths = collect_local_images(&local_sources);
        let remote_paths = remote_handle.join().unwrap_or_default();

        // A wallpaper the user deleted can still be on disk when a download
        // finished after the delete, so the grid consults the blocklist rather
        // than trusting the directory listing alone.
        let blocked: std::collections::HashSet<String> =
            aura_core::state::block_snapshot().into_iter().collect();
        let remote_paths: Vec<PathBuf> = remote_paths
            .into_iter()
            .filter(|path| {
                !aura_core::state::cache_key_of(path)
                    .is_some_and(|key| blocked.contains(&key))
            })
            .collect();

        // Rank tasks by IO cost so the cheapest entries fill the grid first:
        // indexed+local, indexed+remote, warm+local, warm+remote, then the
        // cold decodes. An index hit without its thumbnail on disk still needs
        // a full source decode, so it counts as cold despite the metadata.
        let scan_index = load_scan_index();
        let mut tasks: VecDeque<ScanTask> = VecDeque::new();
        let mut tiers: [Vec<ScanTask>; 5] = Default::default();
        for (local, paths) in [(true, local_paths), (false, remote_paths)] {
            for path in paths {
                let known = scan_index_lookup(&scan_index, &path);
                let warm = thumb_path_for(&path).exists();
                let task = ScanTask {
                    path,
                    local,
                    warm,
                    known,
                };
                let indexed = task.known.is_some() && task.warm;
                let tier = match (indexed, task.warm, task.local) {
                    (true, _, true) => 0,
                    (true, _, false) => 1,
                    (false, true, true) => 2,
                    (false, true, false) => 3,
                    _ => 4,
                };
                tiers[tier].push(task);
            }
        }
        for tier in tiers {
            tasks.extend(tier);
        }

        let total = tasks.len();
        let info_total = total;
        let warm_total = info_total - tasks.iter().filter(|t| !t.warm).count();
        let queue = Arc::new(Mutex::new(tasks));
        let (result_tx, result_rx) = mpsc::channel::<ProbedResult>();

        let worker_count = probe_worker_count().min(total.max(1));
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let queue = queue.clone();
            let tx: Sender<ProbedResult> = result_tx.clone();
            workers.push(thread::spawn(move || {
                // Decoding 4K wallpapers is pure background work: at normal
                // priority a full-core pool starves the live wallpaper renderer
                // and the whole screen hitches while the grid fills itself in.
                lower_current_thread_priority();
                loop {
                    if SCAN_GENERATION.load(AtomicOrdering::SeqCst) != generation {
                        break;
                    }
                    let task = match queue.lock() {
                        Ok(mut guard) => guard.pop_front(),
                        Err(_) => break,
                    };
                    let Some(task) = task else { break };
                    if let Some(result) = probe_entry(&task.path, task.local, task.known) {
                        if tx.send(result).is_err() {
                            break;
                        }
                    }
                }
            }));
        }
        // Dropping our last external sender lets the collector see
        // `Disconnected` once every worker has exited.
        drop(result_tx);

        let mut batch: Vec<ProbedResult> = Vec::with_capacity(PROGRESS_BATCH);
        let mut reset = true;
        let mut shown = 0usize;
        loop {
            if SCAN_GENERATION.load(AtomicOrdering::SeqCst) != generation {
                // Hidden/closed: drop the partial batch, never touch the grid.
                batch.clear();
                break;
            }
            match result_rx.recv_timeout(PARTIAL_FLUSH) {
                Ok(item) => {
                    batch.push(item);
                    if batch.len() >= PROGRESS_BATCH {
                        shown += flush_batch(&ui_weak, &state, &mut batch, &mut reset, false);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !batch.is_empty() {
                        shown += flush_batch(&ui_weak, &state, &mut batch, &mut reset, false);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    shown += flush_batch(&ui_weak, &state, &mut batch, &mut reset, true);
                    break;
                }
            }
        }
        for worker in workers {
            let _ = worker.join();
        }

        if SCAN_GENERATION.load(AtomicOrdering::SeqCst) != generation {
            return;
        }

        // Persist what this scan learned so the next open re-derives the grid
        // from the index instead of re-probing every source file.
        let index: ScanIndex = state
            .lock()
            .map(|guard| {
                guard
                    .entries
                    .iter()
                    .map(|entry| {
                        (
                            entry.path.clone(),
                            ScanIndexEntry {
                                mtime: entry.modified,
                                len: entry.bytes,
                                width: entry.width,
                                height: entry.height,
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        save_scan_index(&index);
        SCAN_RUNNING.store(false, AtomicOrdering::SeqCst);

        info!(
            scanned = info_total,
            warm = warm_total,
            shown,
            workers = worker_count,
            "wallpaper picker scanned available wallpapers (tiered, parallel)"
        );
    });
}

struct ScanTask {
    path: PathBuf,
    local: bool,
    warm: bool,
    /// Persisted probe metadata whose mtime+len the scheduler already verified
    /// against the file, letting the worker skip opening the source entirely.
    known: Option<(u32, u32, u64, u64)>,
}

/// Push the current thread below normal priority so background probing cannot
/// out-prioritise the wallpaper render loop or the picker's own event loop.
#[cfg(windows)]
fn lower_current_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[cfg(not(windows))]
fn lower_current_thread_priority() {}

type ProbedResult = PickerEntry;

/// Probe threads scale with the machine but cap out — the bottleneck is the
/// disk queue plus image decode, both of which saturate well before 8 threads.
fn probe_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1).max(1))
        .unwrap_or(2)
        .min(MAX_SCAN_WORKERS)
}

/// Emit `batch` to the UI thread; returns how many entries were merged.
fn flush_batch(
    ui_weak: &slint::Weak<AuraWindow>,
    state: &Arc<Mutex<PickerState>>,
    batch: &mut Vec<ProbedResult>,
    reset: &mut bool,
    done: bool,
) -> usize {
    if batch.is_empty() && !done {
        return 0;
    }
    let count = batch.len();
    let should_reset = std::mem::replace(reset, false);
    push_batch(ui_weak, state, std::mem::take(batch), should_reset, done);
    count
}

/// Merge a batch of entries into the shared list and refresh the grid on the
/// UI thread; `done` also clears the loading indicator.
///
/// With the virtualized grid a model reset is cheap — only the rows near the
/// viewport are instantiated — so every batch simply resets instead of
/// splicing single rows like the non-virtualized grid had to.
fn push_batch(
    ui_weak: &slint::Weak<AuraWindow>,
    state: &Arc<Mutex<PickerState>>,
    batch: Vec<ProbedResult>,
    reset: bool,
    done: bool,
) {
    let ui_weak = ui_weak.clone();
    let state = state.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        if let Ok(mut guard) = state.lock() {
            merge_batch(&mut guard, batch, reset);
            rebuild_collection_views(&mut guard);
            push_collection_options(&ui, &guard, None);
            ui.set_total_count(guard.entries.len() as i32);
            ui.set_shown_count(guard.row_indices.len() as i32);
        }
        notify_grid_reset(&ui);
        if done {
            ui.set_loading(false);
        }
    });
}

/// Tell the ListView the rows changed. The model itself lives on the UI
/// thread (it must: `ModelNotify` is not `Send`), so the scan side only ships
/// entries through the shared state and the event-loop closure re-derives the
/// model from the window's `rows` property.
fn notify_grid_reset(ui: &AuraWindow) {
    let rows = ui.get_rows();
    if let Some(grid) = rows.as_any().downcast_ref::<GridModel>() {
        grid.notify_reset();
    }
}

/// Merge freshly probed wallpapers into the shared list at their sorted
/// position.
fn merge_batch(state: &mut PickerState, batch: Vec<ProbedResult>, reset: bool) {
    if reset {
        // Keep online previews while a scan runs: the user may be browsing
        // results that have no local file yet. They are dropped explicitly
        // when the window is shown again (see the show hook in `wire_picker`).
        state.entries.retain(|entry| entry.preview_url.is_some());
        state.row_indices.clear();
    }
    for entry in batch {
        // A wallpaper the active filters hide joins `entries` but not the
        // visible list; a filter change later re-derives the list wholesale.
        let position = entry_passes(state, &entry)
            .then(|| insert_position(state, &entry));
        let index = state.entries.len();
        state.entries.push(entry);
        if let Some(position) = position {
            state.row_indices.insert(position, index);
        }
    }
}

/// Re-derive the visible (filtered + sorted) index list from `entries`.
///
/// Only user actions (search, source, sort, favorite, delete) take this path;
/// a scan merge keeps the incremental splice above.
fn rebuild_visible(state: &mut PickerState) {
    let sort_index = state.filter.sort_index;
    let mut visible: Vec<usize> = (0..state.entries.len())
        .filter(|&index| entry_passes(state, &state.entries[index]))
        .collect();
    visible.sort_by(|&a, &b| {
        entry_order(
            &state.entries[a],
            &state.entries[b],
            sort_index,
            &state.manual_order,
            &state.usage,
            &state.monitor_apply,
        )
    });
    state.row_indices = visible;
}

/// Rebuild the visible list after a filter change and reset the row model.
fn refresh_cells(ui: &AuraWindow, state: &Arc<Mutex<PickerState>>, model: &GridModel) {
    let Ok(mut guard) = state.lock() else {
        return;
    };
    let total = guard.entries.len() as i32;
    rebuild_visible(&mut guard);
    model.notify_reset();
    ui.set_total_count(total);
    ui.set_shown_count(guard.row_indices.len() as i32);
}

/// Does this entry survive the currently active search / source / resolution /
/// favorites filters?
fn entry_passes(state: &PickerState, entry: &PickerEntry) -> bool {
    let filter = &state.filter;
    if !state.active_collections.is_empty() {
        let id = entry_collection_id(entry, &state.sources);
        if !state.active_collections.contains(&id) {
            return false;
        }
    }
    if filter.favorites_only && !state.favorites.contains(entry.path.as_str()) {
        return false;
    }
    match filter.source_index {
        1 if entry.local => return false,
        2 if !entry.local => return false,
        _ => {}
    }
    if filter.min_height > 0 && entry.longest_edge() < filter.min_height {
        return false;
    }
    if !filter.search.is_empty() {
        let search = filter.search.to_lowercase();
        if !entry.name.to_lowercase().contains(&search)
            && !entry.path.to_lowercase().contains(&search)
        {
            return false;
        }
    }
    true
}

/// Row the entry belongs at, given the current sort order. Scanning for the
/// first row that sorts after it keeps equal entries in probe order, matching
/// the stable sort used by [`rebuild_visible`].
fn insert_position(state: &PickerState, entry: &PickerEntry) -> usize {
    let sort_index = state.filter.sort_index;
    state
        .row_indices
        .iter()
        .position(|&index| {
            entry_order(
                entry,
                &state.entries[index],
                sort_index,
                &state.manual_order,
                &state.usage,
                &state.monitor_apply,
            ) == Ordering::Less
        })
        .unwrap_or(state.row_indices.len())
}

/// The one sort order used by both the incremental grid and full rebuilds, so
/// a wallpaper streaming in during a scan lands exactly where a re-filter
/// would put it.
fn entry_order(
    a: &PickerEntry,
    b: &PickerEntry,
    sort_index: i32,
    manual: &[String],
    usage: &HashMap<String, (u64, u64)>,
    current: &HashMap<String, (String, String)>,
) -> Ordering {
    // Wallpapers already on screen stay pinned to the front under every sort,
    // so the current wallpaper is always the first card in the grid.
    let a_current = current.contains_key(a.path.as_str());
    let b_current = current.contains_key(b.path.as_str());
    if a_current != b_current {
        return if a_current {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }

    // Results of the latest online fetch stay grouped in front (behind the
    // current wallpaper) so "which ones are new" is obvious after a fetch.
    let a_fresh = a.preview_url.is_some();
    let b_fresh = b.preview_url.is_some();
    if a_fresh != b_fresh {
        return if a_fresh {
            Ordering::Less
        } else {
            Ordering::Greater
        };
    }

    match sort_index {
        1 => b.name.to_lowercase().cmp(&a.name.to_lowercase()),
        2 => b.modified.cmp(&a.modified),
        3 => a.modified.cmp(&b.modified),
        4 => b
            .longest_edge()
            .cmp(&a.longest_edge())
            .then_with(|| b.bytes.cmp(&a.bytes)),
        5 => b.bytes.cmp(&a.bytes),
        6 => manual_position(manual, &a.path)
            .cmp(&manual_position(manual, &b.path))
            .then_with(|| b.modified.cmp(&a.modified)),
        7 => usage_key(usage, &b.path)
            .cmp(&usage_key(usage, &a.path))
            .then_with(|| b.modified.cmp(&a.modified)),
        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
    }
}

/// The "最常用" sort key: apply count first, then recency. Wallpapers the
/// counters never saw sort behind everything else, newest-first (the
/// tie-break in [`entry_order`]).
fn usage_key(usage: &HashMap<String, (u64, u64)>, path: &str) -> (u64, u64) {
    usage.get(path).copied().unwrap_or((0, 0))
}

/// Where `path` sits in the dragged order; unknown wallpapers sort behind
/// every arranged one (the mtime tie-break in [`entry_order`] orders them
/// newest-first among themselves).
fn manual_position(manual: &[String], path: &str) -> usize {
    manual
        .iter()
        .position(|entry| entry == path)
        .unwrap_or(usize::MAX)
}

/// Move the dragged card onto grid row `to_row` and switch the filter to the
/// manual ("拖动顺序") sort. Returns whether anything changed.
///
/// The stored order lists every wallpaper the picker knows: the reordered
/// visible rows first, then everything the active filters hid (kept in their
/// previous relative order), then never-arranged entries. That way a drag
/// under a filter shuffles only what is on screen.
fn apply_manual_reorder(state: &mut PickerState, dragged: &str, to_row: usize) -> bool {
    let visible: Vec<String> = state
        .row_indices
        .iter()
        .map(|&index| state.entries[index].path.clone())
        .collect();
    let Some(from) = visible.iter().position(|path| path == dragged) else {
        return false;
    };
    let to = to_row.min(visible.len().saturating_sub(1));
    if from == to {
        return false;
    }

    let mut order = visible.clone();
    let moved = order.remove(from);
    order.insert(to, moved);

    for path in &state.manual_order {
        if !order.contains(path) {
            order.push(path.clone());
        }
    }
    for entry in &state.entries {
        if !order.contains(&entry.path) {
            order.push(entry.path.clone());
        }
    }
    state.manual_order = order;
    state.filter.sort_index = MANUAL_SORT_INDEX;
    true
}

/// One thumbnail decode job handed to the background worker pool.
struct ThumbJob {
    path: String,
    row: usize,
}

/// Decode workers, created on first use. Two threads are enough for a handful
/// of 256px PNGs while staying well away from the CPU the live renderer needs.
static THUMB_DECODE_TX: OnceLock<Sender<ThumbJob>> = OnceLock::new();

/// The grid asks for a row's thumbnails on the UI thread. Never decode here:
/// a fullscreen/maximize makes many rows visible at once, and decoding them
/// inline is exactly the hitch the user feels. A cache hit returns the image,
/// a miss returns an empty placeholder and queues the decode; the worker
/// invalidates the row when the image lands.
fn thumbnail_for_row(thumb_path: &str, row: usize) -> SlintImage {
    let cached = THUMB_CACHE.with(|cache| cache.borrow().get(thumb_path).cloned());
    if let Some(image) = cached {
        return image;
    }
    schedule_thumb_decode(thumb_path, row);
    SlintImage::default()
}

fn schedule_thumb_decode(thumb_path: &str, row: usize) {
    let already_queued = PENDING_THUMBS.with(|pending| {
        !pending.borrow_mut().insert(thumb_path.to_string())
    });
    if already_queued {
        return;
    }
    let tx = THUMB_DECODE_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ThumbJob>();
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..2 {
            let rx = rx.clone();
            thread::spawn(move || loop {
                // Thumbnail decoding is pure background work: keep it below
                // normal so the picker's own event loop wins the CPU while the
                // window is being resized/maximized.
                lower_current_thread_priority();
                let job = match rx.lock() {
                    Ok(guard) => guard.recv(),
                    Err(_) => break,
                };
                let Ok(job) = job else { break };
                let decoded = decode_thumb_rgba(Path::new(&job.path));
                let path = job.path;
                let row = job.row;
                let _ = slint::invoke_from_event_loop(move || {
                    finish_thumb_decode(path, row, decoded);
                });
            });
        }
        tx
    });
    if tx
        .send(ThumbJob {
            path: thumb_path.to_string(),
            row,
        })
        .is_err()
    {
        PENDING_THUMBS.with(|pending| {
            pending.borrow_mut().remove(thumb_path);
        });
    }
}

fn decode_thumb_rgba(path: &Path) -> Option<(Vec<u8>, u32, u32)> {
    let rgba = image::open(path).ok()?.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    Some((rgba.into_raw(), width, height))
}

/// Runs on the UI thread when a background decode finishes: cache the pixels and
/// invalidate only that row, so the grid fills in without a blocking decode.
fn finish_thumb_decode(path: String, row: usize, decoded: Option<(Vec<u8>, u32, u32)>) {
    PENDING_THUMBS.with(|pending| {
        pending.borrow_mut().remove(&path);
    });
    let Some((bytes, width, height)) = decoded else {
        return;
    };
    let expected = width as usize * height as usize * 4;
    if bytes.len() != expected {
        return;
    }
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
    buffer.make_mut_bytes().copy_from_slice(&bytes);
    let image = SlintImage::from_rgba8(buffer);
    cache_thumbnail(&path, image);
    schedule_row_refresh(row);
}

/// Coalesce thumbnail-completion repaints: at most one row invalidation per
/// row per ~80ms, so a screenful of decoded thumbnails does not trigger a
/// repaint storm while the user is resizing/maximizing the window.
fn schedule_row_refresh(row: usize) {
    PENDING_ROW_REFRESH.with(|rows| {
        rows.borrow_mut().insert(row);
    });
    ROW_REFRESH_TIMER.with(|slot| {
        if slot.borrow().is_some() {
            return;
        }
        let timer = Timer::default();
        timer.start(TimerMode::SingleShot, Duration::from_millis(80), || {
            ROW_REFRESH_TIMER.with(|slot| *slot.borrow_mut() = None);
            let rows: Vec<usize> = PENDING_ROW_REFRESH.with(|rows| {
                rows.borrow_mut().drain().collect()
            });
            GRID_MODEL.with(|cell| {
                if let Some(model) = cell.borrow().as_ref() {
                    for row in rows {
                        model.notify.row_changed(row);
                    }
                }
            });
        });
        *slot.borrow_mut() = Some(timer);
    });
}

/// Load a thumbnail through the UI-thread cache, decoding it at most once.
/// Only the tests call this synchronously; `row_data` goes through
/// [`thumbnail_for_row`] so it never blocks the UI thread.
#[cfg(test)]
fn cached_thumbnail(thumb_path: &str) -> Option<SlintImage> {
    if let Some(image) = THUMB_CACHE.with(|cache| cache.borrow().get(thumb_path).cloned()) {
        return Some(image);
    }
    let (bytes, width, height) = decode_thumb_rgba(Path::new(thumb_path))?;
    let expected = width as usize * height as usize * 4;
    if bytes.len() != expected {
        return None;
    }
    let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(width, height);
    buffer.make_mut_bytes().copy_from_slice(&bytes);
    let image = SlintImage::from_rgba8(buffer);
    cache_thumbnail(thumb_path, image.clone());
    Some(image)
}

fn cache_thumbnail(thumb_path: &str, image: SlintImage) {
    THUMB_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.contains_key(thumb_path) {
            cache.insert(thumb_path.to_string(), image);
            return;
        }
        if cache.len() >= THUMB_CACHE_MAX {
            THUMB_CACHE_ORDER.with(|order| {
                let mut order = order.borrow_mut();
                while cache.len() >= THUMB_CACHE_MAX {
                    match order.pop_front() {
                        Some(oldest) => {
                            cache.remove(&oldest);
                        }
                        None => break,
                    }
                }
            });
        }
        cache.insert(thumb_path.to_string(), image);
        THUMB_CACHE_ORDER.with(|order| order.borrow_mut().push_back(thumb_path.to_string()));
    });
}

/// Read dimensions / size / mtime, make (or reuse) a thumbnail file, and
/// return the entry. No pixels are produced here — the grid model decodes a
/// thumbnail when its row scrolls into view, so the workers only make sure the
/// file exists. `known` carries index metadata the scheduler verified; an
/// indexed task never opens the source file at all.
fn probe_entry(path: &Path, local: bool, known: Option<(u32, u32, u64, u64)>) -> Option<PickerEntry> {
    let (width, height, bytes, modified) = match known {
        Some((width, height, bytes, modified)) => (width, height, bytes, modified),
        None => {
            let metadata = std::fs::metadata(path).ok()?;
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            let (width, height) = image::image_dimensions(path).ok()?;
            (width, height, metadata.len(), modified)
        }
    };
    let thumb_path = make_thumbnail(path)?;
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();

    Some(PickerEntry {
        path: path.to_string_lossy().into_owned(),
        name,
        thumb_path,
        local,
        width,
        height,
        bytes,
        modified,
        preview_url: None,
        collection_id: None,
    })
}

/// Directory that holds the shared thumbnail PNGs. Lives under the OS temp
/// dir so it is cheap to blow away and does not touch the user's cache.
fn thumb_dir() -> PathBuf {
    std::env::temp_dir().join("aura-wallpaper-thumbs")
}

fn ensure_thumb_dir() {
    let _ = std::fs::create_dir_all(thumb_dir());
    if !PREVIEWS_CLEANED.swap(true, AtomicOrdering::SeqCst) {
        let _ = std::fs::remove_dir_all(thumb_dir().join("previews"));
    }
}

/// Delete thumbnail files left by an earlier naming scheme or size. They are
/// pure cache: a size bump regenerates them on the next scan, and without
/// this the old files would linger in the temp dir forever.
fn prune_stale_thumbs() {
    let suffix = format!(".w{THUMB_LONG_EDGE}.png");
    let Ok(entries) = std::fs::read_dir(thumb_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_png = path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
        if is_png && !path.to_string_lossy().ends_with(&suffix) {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Deterministic thumbnail path for a source image (blake3 of the absolute
/// path string, versioned with the thumbnail size so a size change regenerates
/// instead of reusing). Called from the scheduler to pre-tier tasks without
/// opening either file.
fn thumb_path_for(path: &Path) -> PathBuf {
    let key = blake3::hash(path.to_string_lossy().as_bytes())
        .to_hex()
        .to_string();
    thumb_dir().join(format!("{key}.w{THUMB_LONG_EDGE}.png"))
}

/// Probe metadata persisted for one wallpaper, so a re-open can rebuild its
/// grid entry without opening the (potentially huge) source file again.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScanIndexEntry {
    mtime: u64,
    len: u64,
    width: u32,
    height: u32,
}

/// Path → probe metadata, stored next to the thumbnails.
type ScanIndex = HashMap<String, ScanIndexEntry>;

fn scan_index_path() -> PathBuf {
    thumb_dir().join("index.json")
}

fn load_scan_index() -> ScanIndex {
    match std::fs::read(scan_index_path()) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Persist the index for the wallpapers the scan just saw (this also prunes
/// entries for files that have disappeared). A plain write is fine: a torn
/// file only costs one re-probe on the next open.
fn save_scan_index(index: &ScanIndex) {
    if let Ok(payload) = serde_json::to_vec(index) {
        let _ = std::fs::write(scan_index_path(), payload);
    }
}

/// The persisted probe metadata for `path`, when mtime and size both still
/// match. The stat this performs is the scheduler's only touch of the source
/// file for an indexed wallpaper — the worker then skips `image_dimensions`
/// and the second stat entirely.
fn scan_index_lookup(index: &ScanIndex, path: &Path) -> Option<(u32, u32, u64, u64)> {
    let entry = index.get(path.to_string_lossy().as_ref())?;
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    if metadata.len() != entry.len || modified != entry.mtime {
        return None;
    }
    Some((entry.width, entry.height, entry.len, entry.mtime))
}

/// Create (or reuse) a thumbnail file and return its path. Nothing is decoded
/// here on the warm path — the virtualized grid decodes when the row becomes
/// visible, so the workers only guarantee the file exists.
pub(crate) fn make_thumbnail(path: &Path) -> Option<String> {
    let output = thumb_path_for(path);

    if !output.exists() {
        let source = image::open(path).ok()?;
        let (width, height) = image::GenericImageView::dimensions(&source);
        // Fit inside a THUMB_LONG_EDGE square: a portrait source would
        // otherwise keep its long side at full thumbnail width and cost
        // several times the memory of a landscape one.
        let longest = width.max(height);
        let (target_width, target_height) = if longest <= THUMB_LONG_EDGE {
            (width, height)
        } else {
            let scale = THUMB_LONG_EDGE as f32 / longest as f32;
            let scaled = |dimension: u32| (dimension as f32 * scale).round().max(1.0) as u32;
            (scaled(width), scaled(height))
        };
        let thumbnail = source.thumbnail(target_width, target_height);
        if let Err(error) = thumbnail.save(&output) {
            warn!(error = %error, path = %path.display(), "failed to save wallpaper thumbnail");
            return None;
        }
    }

    Some(output.to_string_lossy().into_owned())
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= KB * KB * KB {
        format!("{:.1} GB", value / (KB * KB * KB))
    } else if value >= KB * KB {
        format!("{:.1} MB", value / (KB * KB))
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Panel combo-box selections, in the exact order of the `.slint` models.
const PANEL_SORTING: &[&str] = &[
    "random",
    "date_added",
    "toplist",
    "views",
    "favorites",
    "relevance",
];
const PANEL_TOP_RANGE: &[&str] = &["1d", "3d", "1w", "1M", "3M", "6M", "1y"];
const PANEL_ATLEAST: &[&str] = &["", "1920x1080", "2560x1440", "3840x2160"];
/// Dominant colour as the hex code Wallhaven expects; `""` means no filter.
const PANEL_COLORS: &[&str] = &[
    "", "000000", "ffffff", "999999", "cc0000", "ff9900", "ffff00", "336600", "66cccc", "0066cc",
    "663399", "ea4c88", "random",
];

fn panel_value(table: &'static [&'static str], index: i32) -> &'static str {
    table.get(index.max(0) as usize).copied().unwrap_or("")
}

fn optional_panel(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// The fetch panel's combo boxes, still as `.slint` model indices.
struct PanelSelection {
    query: String,
    count: i32,
    sorting: i32,
    order: i32,
    top_range: i32,
    atleast: i32,
    colors: i32,
}

/// Turn the fetch panel controls into a concrete Wallhaven query. The tick
/// boxes come from the shared state, the combo boxes from the callback args.
fn build_fetch_request(
    default_wallhaven: &Option<SourceConfig>,
    filters: &FetchFilters,
    panel: PanelSelection,
) -> FetchRequest {
    let PanelSelection {
        query,
        count,
        sorting,
        order,
        top_range,
        atleast,
        colors,
    } = panel;
    let default_api_key = match default_wallhaven {
        Some(SourceConfig::Wallhaven { api_key, .. }) => api_key.clone(),
        _ => None,
    };

    let query = query.trim().to_string();
    let sorting = panel_value(PANEL_SORTING, sorting);
    FetchRequest {
        query: if query.is_empty() { None } else { Some(query) },
        // Ticked boxes are sent as the names Wallhaven's own UI uses; the source
        // normalises them into the bit flags the API actually honours.
        categories: filters.list(FetchGroup::Categories),
        purity: filters.list(FetchGroup::Purity),
        sorting: sorting.to_string(),
        top_range: panel_value(PANEL_TOP_RANGE, top_range).to_string(),
        atleast: optional_panel(panel_value(PANEL_ATLEAST, atleast)),
        ratios: optional_panel(&filters.list(FetchGroup::Ratios)),
        formats: optional_panel(&filters.list(FetchGroup::Formats)),
        colors: optional_panel(panel_value(PANEL_COLORS, colors)),
        order: if sorting == "random" {
            None
        } else {
            // The site only ever sends `asc`; descending is its implicit default.
            (order == 1).then(|| "asc".to_string())
        },
        max_items: count.clamp(1, 300) as usize,
        api_key: default_api_key,
    }
}

/// Identity of one fetch panel selection. Equal signatures mean "same search",
/// so the next click continues paging where the previous one stopped instead
/// of re-reading page 1 and showing the same wallpapers again.
fn fetch_signature(request: &FetchRequest) -> String {
    format!(
        "{:?}|{}|{}|{}|{}|{:?}|{:?}|{:?}|{:?}|{:?}|{}",
        request.query,
        request.categories,
        request.purity,
        request.sorting,
        request.top_range,
        request.atleast,
        request.ratios,
        request.formats,
        request.colors,
        request.order,
        request.max_items,
    )
}

/// The panel's filters as a wallhaven.cc **search page** URL, so the same
/// conditions can be browsed on the website itself.
///
/// The page takes the same bit-flag form as the API, and it is the human
/// readable lists that would silently widen a search here too.
fn wallhaven_search_page(request: &FetchRequest) -> std::result::Result<String, url::ParseError> {
    use aura_core::sources::wallhaven::{normalize_categories, normalize_purity};
    let mut url = url::Url::parse("https://wallhaven.cc/search")?;
    {
        let mut query = url.query_pairs_mut();
        if let Some(q) = &request.query {
            query.append_pair("q", q);
        }
        query.append_pair("categories", &normalize_categories(&request.categories));
        query.append_pair("purity", &normalize_purity(&request.purity));
        query.append_pair("sorting", &request.sorting);
        if request.sorting == "toplist" {
            query.append_pair("topRange", &request.top_range);
        }
        for (key, value) in [
            ("atleast", &request.atleast),
            ("ratios", &request.ratios),
            ("formats", &request.formats),
            ("colors", &request.colors),
            ("order", &request.order),
        ] {
            if let Some(value) = value {
                query.append_pair(key, value);
            }
        }
        query.append_pair("page", "1");
    }
    Ok(url.to_string())
}

/// Browse Wallhaven without downloading wallpapers: fetch metadata for the
/// whole requested batch, download only the small CDN thumbnails and put them
/// in the grid as previews. The full-size image is fetched only when the user
/// picks one, so asking for 100 results stays fast.
fn spawn_fetch(
    ui_weak: slint::Weak<AuraWindow>,
    state: Arc<Mutex<PickerState>>,
    cache: Arc<CacheManager>,
    request: FetchRequest,
) {
    set_fetching_with_progress(&ui_weak, true, "正在查询 Wallhaven…".to_string(), 0.0);

    // Same panel selection as the last browse → keep the on-screen previews and
    // continue from the next page; a changed selection starts over. The page
    // cursor and the already-shown URLs come from disk, so this also holds
    // after the app is closed and started again.
    let signature = fetch_signature(&request);
    let (start_page, continues, known_seen, browse_path) = state
        .lock()
        .map(|guard| {
            (
                guard
                    .remote_cursors
                    .get(&signature)
                    .copied()
                    .unwrap_or(1)
                    .max(1),
                guard.fetch_signature == signature,
                guard.remote_seen.clone(),
                guard.browse_memory_path.clone(),
            )
        })
        .unwrap_or_else(|_| {
            (
                1,
                false,
                HashSet::new(),
                std::env::temp_dir().join("aura-remote-browse.json"),
            )
        });

    thread::spawn(move || {
        let download_dir = match cache.ensure_remote_source_dir("wallhaven") {
            Ok(dir) => dir,
            Err(error) => {
                set_fetching(&ui_weak, false, format!("无法准备缓存目录：{error}"));
                return;
            }
        };

        let source_config = SourceConfig::Wallhaven {
            query: request.query.clone(),
            categories: Some(request.categories),
            purity: Some(request.purity),
            sorting: Some(request.sorting),
            top_range: Some(request.top_range),
            atleast: request.atleast,
            ratios: request.ratios,
            formats: request.formats,
            colors: request.colors,
            order: request.order,
            max_items: request.max_items,
            api_key: request.api_key,
        };

        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                set_fetching(&ui_weak, false, format!("无法启动下载运行时：{error}"));
                return;
            }
        };

        // Snapshot the list size before this fetch so the final status can say
        // whether the library actually grew, not just that a fetch happened.
        let (previous_total, previous_previews) = state
            .lock()
            .map(|guard| {
                (
                    guard.entries.len(),
                    guard
                        .entries
                        .iter()
                        .filter(|entry| entry.preview_url.is_some())
                        .count(),
                )
            })
            .unwrap_or((0, 0));

        // Advance the browse cursor and remember which results were actually
        // shown. Persisted immediately so a later launch never re-fetches them.
        let remember = |next_page: u32, shown: &[String]| {
            if let Ok(mut guard) = state.lock() {
                guard.fetch_signature = signature.clone();
                guard.remote_cursors.insert(signature.clone(), next_page);
                for url in shown {
                    guard.remote_seen.insert(remote_seen_key(url));
                }
                if guard.remote_cursors.len() > MAX_BROWSE_CURSORS {
                    let mut keys: Vec<String> =
                        guard.remote_cursors.keys().cloned().collect();
                    keys.sort();
                    for key in keys.into_iter().skip(MAX_BROWSE_CURSORS) {
                        guard.remote_cursors.remove(&key);
                    }
                }
                if guard.remote_seen.len() > MAX_REMOTE_SEEN {
                    let excess = guard.remote_seen.len() - MAX_REMOTE_SEEN;
                    let victims: Vec<String> =
                        guard.remote_seen.iter().take(excess).cloned().collect();
                    for victim in victims {
                        guard.remote_seen.remove(&victim);
                    }
                }
                save_browse_memory(&browse_path, &guard.remote_seen, &guard.remote_cursors);
            }
        };

        let outcome: Result<(usize, usize, usize, usize, usize)> = runtime.block_on(async {
            let source = WallhavenSource::new(&source_config, download_dir.clone())?;
            let (all, next_page) = source.refresh_previews_from(start_page).await?;
            let found = all.len();
            // The pages were read: remember where the next browse continues,
            // and commit the panel signature only once the query succeeded.
            remember(next_page, &[]);
            if !continues {
                // A different panel selection replaces the previous session's
                // previews, even when this one yields no new result at all.
                apply_fetch_batch(&ui_weak, &state, Vec::new(), true);
            }
            if found == 0 {
                return Ok((0, 0, 0, 0, 0));
            }

            // The panel talks to the network directly, so it has to honour the
            // blocklist itself: never show what the user deleted. It also skips
            // wallpapers already in the grid (downloaded files or previews from
            // this same continued session), plus results that repeat within
            // this batch.
            let blocked: HashSet<String> =
                aura_core::state::block_snapshot().into_iter().collect();
            let (existing_keys, existing_urls): (HashSet<String>, HashSet<String>) = state
                .lock()
                .map(|guard| {
                    let keys = guard
                        .entries
                        .iter()
                        .filter(|entry| entry.preview_url.is_none())
                        .filter_map(|entry| {
                            aura_core::state::cache_key_of(Path::new(&entry.path))
                        })
                        .collect();
                    let urls = if continues {
                        guard
                            .entries
                            .iter()
                            .filter_map(|entry| entry.preview_url.clone())
                            .collect()
                    } else {
                        HashSet::new()
                    };
                    (keys, urls)
                })
                .unwrap_or_default();
            let mut seen = HashSet::new();
            let mut previews = Vec::with_capacity(found);
            for preview in all {
                let candidate = ImageCandidate::rss(
                    String::new(),
                    preview.image_url.clone(),
                    download_dir.clone(),
                    None,
                );
                let Some(key) = candidate.cache_key() else {
                    continue;
                };
                if blocked.contains(&key)
                    || existing_keys.contains(&key)
                    || existing_urls.contains(&preview.image_url)
                    || known_seen.contains(&key[..16])
                    || !seen.insert(key)
                {
                    continue;
                }
                previews.push(preview);
            }
            let skipped = found - previews.len();
            let total = previews.len();
            if total == 0 {
                return Ok((0, skipped, 0, 0, found));
            }
            set_fetching_with_progress(
                &ui_weak,
                true,
                format!("找到 {total} 张，开始加载缩略图…"),
                0.0,
            );

            // Keep previous files while the new batch downloads: the grid may
            // still be showing them, and they are tiny (~50 KB each).
            let preview_dir = thumb_dir().join("previews");
            std::fs::create_dir_all(&preview_dir)?;
            // Preview rows join the remote cache collection right away, so the
            // "在线壁纸" filter shows them before any original is downloaded.
            let remote_collection = format!(
                "{}{}",
                aura_core::monitor_collections::REMOTE_COLLECTION_PREFIX,
                aura_core::monitor_collections::normalize_path(&download_dir)
            );

            // Thumbnails are ~50 KB each; six in flight makes a 100-item browse
            // a couple of seconds instead of downloading 100 full wallpapers.
            const THUMB_CONCURRENCY: usize = 6;
            let mut pending = previews.into_iter();
            let mut inflight = tokio::task::JoinSet::new();
            let spawn_next = |inflight: &mut tokio::task::JoinSet<_>,
                                  preview: Option<WallhavenPreview>,
                                  preview_dir: &Path| {
                if let Some(preview) = preview {
                    let preview_dir = preview_dir.to_path_buf();
                    inflight.spawn(async move {
                        let dest = preview_thumb_file(&preview_dir, &preview.image_url);
                        let result = match preview.thumb_url.as_deref() {
                            Some(url) => {
                                aura_core::sources::wallhaven::download_thumbnail_to(url, &dest)
                                    .await
                            }
                            None => Err(anyhow::anyhow!("结果没有缩略图地址")),
                        };
                        (preview, dest, result)
                    });
                }
            };
            for _ in 0..THUMB_CONCURRENCY {
                spawn_next(&mut inflight, pending.next(), &preview_dir);
            }

            const FETCH_BATCH: usize = 24;
            let mut loaded = 0usize;
            let mut failed = 0usize;
            let mut shown_urls: Vec<String> = Vec::with_capacity(total);
            let mut batch = Vec::with_capacity(FETCH_BATCH);
            while let Some(joined) = inflight.join_next().await {
                match joined {
                    Ok((preview, dest, Ok(()))) => {
                        shown_urls.push(preview.image_url.clone());
                        batch.push(preview_entry(
                            preview,
                            dest,
                            loaded,
                            remote_collection.clone(),
                        ));
                        loaded += 1;
                        // Stream results into the grid in page-sized batches so
                        // the user watches the new wallpapers arrive instead of
                        // a silent wait followed by one big pop-in.
                        if batch.len() >= FETCH_BATCH {
                            apply_fetch_batch(
                                &ui_weak,
                                &state,
                                std::mem::take(&mut batch),
                                false,
                            );
                        }
                    }
                    Ok((preview, _dest, Err(error))) => {
                        failed += 1;
                        warn!(url = %preview.image_url, error = %error, "failed to load a wallhaven thumbnail");
                    }
                    Err(error) => {
                        failed += 1;
                        warn!(error = %error, "wallhaven thumbnail task failed");
                    }
                }
                let finished = loaded + failed;
                let progress = finished as f32 / total.max(1) as f32;
                set_fetching_with_progress(
                    &ui_weak,
                    true,
                    format!(
                        "已加载缩略图 {loaded}/{total}（{}%）…",
                        (progress * 100.0).round() as u32
                    ),
                    progress,
                );
                spawn_next(&mut inflight, pending.next(), &preview_dir);
            }
            if !batch.is_empty() {
                apply_fetch_batch(&ui_weak, &state, batch, false);
            }
            // Remember the URLs that really made it into the grid, so closing
            // the app cannot bring them back in a later session.
            remember(next_page, &shown_urls);
            Ok((loaded, skipped, failed, total, found))
        });

        match outcome {
            Ok((loaded, skipped, failed, total, found)) if loaded > 0 => {
                info!(loaded, skipped, failed, total, found, start_page, continuing = continues, previous_total, previous_previews, "wallhaven preview browse finished");
                // A same-selection continuation keeps the earlier previews and
                // only appends; a changed selection replaces every previous
                // preview. Derive the count instead of reading the shared list:
                // the batches are applied on the UI thread asynchronously, so
                // reading it here could race ahead of them.
                let current_total = if continues {
                    previous_total + loaded
                } else {
                    previous_total.saturating_sub(previous_previews) + loaded
                };
                let delta = current_total as i64 - previous_total as i64;
                let mut message = format!(
                    "本次新增 {loaded} 张，列表共 {current_total} 张（此前 {previous_total} 张）"
                );
                if delta > 0 {
                    message.push_str(&format!("，净新增 {delta} 张"));
                } else if delta == 0 {
                    message.push_str("，数量与之前相同");
                } else {
                    message.push_str(&format!("，比之前少 {} 张", -delta));
                }
                if start_page > 1 {
                    message.push_str(&format!("（从第 {start_page} 页续拉）"));
                }
                message.push_str("；新图已标“新”并置顶，设为壁纸时才下载原图");
                if skipped > 0 {
                    message.push_str(&format!("（跳过 {skipped} 张已看过、已下载或已删除的）"));
                }
                if failed > 0 {
                    message.push_str(&format!("，{failed} 张缩略图失败"));
                }
                set_fetching(&ui_weak, false, message);
            }
            Ok((_, skipped, failed, total, _)) if total > 0 && failed > 0 => {
                set_fetching(
                    &ui_weak,
                    false,
                    format!(
                        "拉取到 {total} 条结果，但缩略图全部下载失败（跳过 {skipped} 张）"
                    ),
                );
            }
            Ok((_, skipped, _, _, found)) if found > 0 => {
                set_fetching(
                    &ui_weak,
                    false,
                    format!(
                        "找到 {found} 张，但没有新图（{skipped} 张已看过、已下载或已删除）；再点一次会继续往后翻"
                    ),
                );
            }
            Ok(_) => {
                set_fetching(
                    &ui_weak,
                    false,
                    if continues {
                        "没有更多匹配的壁纸了（已到结果末尾，下次会从第一页重新查找）"
                    } else {
                        "没有匹配的壁纸，换个关键词或分类试试"
                    }
                    .to_string(),
                );
            }
            Err(error) => {
                warn!(error = %error, "wallhaven preview browse failed");
                set_fetching(
                    &ui_weak,
                    false,
                    format!("拉取失败：{error:#}（若站点无法直连，请在设置里配置 proxy）"),
                );
            }
        }
    });
}

/// Append one batch of freshly downloaded previews to the grid and reset the
/// rows on the UI thread. `clear_previous` drops the previous browse results
/// when the first batch of a new fetch arrives, so the highlight never mixes
/// two sessions.
fn apply_fetch_batch(
    ui_weak: &slint::Weak<AuraWindow>,
    state: &Arc<Mutex<PickerState>>,
    batch: Vec<PickerEntry>,
    clear_previous: bool,
) {
    if batch.is_empty() && !clear_previous {
        return;
    }
    let ui_weak = ui_weak.clone();
    let state = state.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        if let Ok(mut guard) = state.lock() {
            if clear_previous {
                guard.entries.retain(|entry| entry.preview_url.is_none());
            }
            // The fetch snapshotted the browse memory before the API call; a
            // wallpaper deleted while the thumbnails were loading must not slip
            // back into the grid through this batch.
            let PickerState {
                entries,
                remote_seen,
                ..
            } = &mut *guard;
            entries.extend(batch.into_iter().filter(|entry| {
                entry
                    .preview_url
                    .as_deref()
                    .map_or(true, |url| !remote_seen.contains(&remote_seen_key(url)))
            }));
            // Browse results are brand new: show newest first so they are not
            // buried under the used-image sort (and pinned above old results).
            guard.filter.sort_index = 2;
            rebuild_visible(&mut guard);
            ui.set_total_count(guard.entries.len() as i32);
            ui.set_shown_count(guard.row_indices.len() as i32);
        }
        ui.set_sort_index(2);
        notify_grid_reset(&ui);
    });
}

/// Stable per-URL file name inside the temporary preview directory.
fn preview_thumb_file(dir: &Path, image_url: &str) -> PathBuf {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    image_url.hash(&mut hasher);
    dir.join(format!("{:016x}.jpg", hasher.finish()))
}

/// Preview rows store the original image URL as their `path`; the wallpaper is
/// only downloaded when the user applies one.
fn is_remote_url(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

/// Download the full-size image behind a preview row, then hand its cache path
/// to the caller (which sends the tray event that actually applies it).
fn download_original_for_preview(
    cache: Arc<CacheManager>,
    url: String,
    on_ready: impl FnOnce(PathBuf) + Send + 'static,
    on_error: impl FnOnce(String) + Send + 'static,
) {
    thread::spawn(move || {
        let result = (|| -> Result<PathBuf> {
            let download_dir = cache.ensure_remote_source_dir("wallhaven")?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let candidate =
                ImageCandidate::rss(String::new(), url.clone(), download_dir, None);
            runtime.block_on(async {
                candidate
                    .resolve_local_path()
                    .await?
                    .context("下载完成后没有得到本地文件")
            })
        })();
        match result {
            Ok(path) => on_ready(path),
            Err(error) => {
                warn!(url = %url, error = %error, "failed to download the selected wallpaper");
                on_error(format!("{error:#}"));
            }
        }
    });
}

/// Turn an online search result into a grid row backed by its thumbnail only.
fn preview_entry(
    preview: WallhavenPreview,
    thumb_path: PathBuf,
    index: usize,
    collection_id: String,
) -> PickerEntry {
    let modified = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
        .saturating_sub(index as u64);
    let name = preview
        .image_url
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("wallhaven")
        .to_string();
    PickerEntry {
        path: preview.image_url.clone(),
        name,
        thumb_path: thumb_path.to_string_lossy().into_owned(),
        local: false,
        width: preview.width,
        height: preview.height,
        bytes: preview.bytes,
        modified,
        preview_url: Some(preview.image_url),
        // Browse results belong to the remote cache they download into, so the
        // "在线壁纸" collection filter keeps showing them; without this they
        // would be filed under the temp thumbnail folder and disappear from the
        // grid while still being counted as "新增".
        collection_id: Some(collection_id),
    }
}

fn set_fetching(ui_weak: &slint::Weak<AuraWindow>, fetching: bool, status: String) {
    set_fetching_with_progress(ui_weak, fetching, status, -1.0);
}

/// `progress`：0..1 的下载进度（驱动 UI 进度条），负数表示暂无可显示的比例。
fn set_fetching_with_progress(
    ui_weak: &slint::Weak<AuraWindow>,
    fetching: bool,
    status: String,
    progress: f32,
) {
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_fetching(fetching);
            ui.set_fetch_status(SharedString::from(status));
            ui.set_fetch_progress(progress);
        }
    });
}

#[cfg(windows)]
pub(crate) fn reveal_in_file_manager(path: &Path) -> Result<()> {
    std::process::Command::new("explorer")
        .arg(format!("/select,{}", path.display()))
        .spawn()
        .with_context(|| format!("failed to open explorer for {}", path.display()))?;
    Ok(())
}

#[cfg(not(windows))]
fn reveal_in_file_manager(_path: &Path) -> Result<()> {
    anyhow::bail!("revealing files is only supported on Windows")
}

/// Hand a fully formed URL to the user's default browser.
///
/// The caller builds the whole URL (percent-encoded query pairs included) and
/// it is passed as one argv entry, so nothing ever reaches a shell.
#[cfg(windows)]
pub(crate) fn open_link(url: &str) -> Result<()> {
    std::process::Command::new("rundll32")
        .arg("url.dll,FileProtocolHandler")
        .arg(url)
        .spawn()
        .with_context(|| format!("failed to open {url}"))?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn open_link(url: &str) -> Result<()> {
    std::process::Command::new("open")
        .arg(url)
        .spawn()
        .with_context(|| format!("failed to open {url}"))?;
    Ok(())
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn open_link(url: &str) -> Result<()> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .with_context(|| format!("failed to open {url}"))?;
    Ok(())
}

fn is_supported_image(path: &Path) -> bool {    matches!(
        path.extension().and_then(|value| value.to_str()),
        Some(ext) if matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::ComponentHandle;

    fn test_state(entries: Vec<PickerEntry>, favorites: Vec<String>) -> Arc<Mutex<PickerState>> {
        Arc::new(Mutex::new(PickerState {
            entries,
            favorites: favorites.into_iter().collect(),
            manual_order: Vec::new(),
            usage: HashMap::new(),
            filter: PickerFilter::default(),
            monitor_names: vec!["显示器 1".into(), "显示器 2".into()],
            monitor_keys: vec!["key-1".into(), "key-2".into()],
            monitors: vec![false, false],
            row_indices: Vec::new(),
            fetch_filters: FetchFilters::default(),
            fetch_signature: String::new(),
            remote_cursors: HashMap::new(),
            remote_seen: HashSet::new(),
            browse_memory_path: std::env::temp_dir().join("aura-browse-memory-test.json"),
            sources: Vec::new(),
            collection_views: Vec::new(),
            active_collections: Vec::new(),
            collection_prefs: Vec::new(),
            collection_sort: 0,
            monitor_colors: Vec::new(),
            monitor_intervals: Vec::new(),
            monitor_apply: HashMap::new(),
        }))
    }

    #[test]
    fn browse_memory_round_trips() {
        let path = std::env::temp_dir().join(format!(
            "aura-browse-memory-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let url = "https://w.wallhaven.cc/full/ab/w1.jpg";
        let mut seen = HashSet::new();
        seen.insert(remote_seen_key(url));
        let mut cursors = HashMap::new();
        cursors.insert("query|nature".to_string(), 7);
        save_browse_memory(&path, &seen, &cursors);

        let (loaded_seen, loaded_cursors) = load_browse_memory(&path);
        let _ = std::fs::remove_file(&path);
        assert!(loaded_seen.contains(&remote_seen_key(url)));
        assert_eq!(remote_seen_key(url).len(), 16, "identifiers stay compact");
        assert_eq!(loaded_cursors.get("query|nature"), Some(&7));
    }

    /// Files written before the compact form stored full URLs; they must still
    /// dedupe after an upgrade instead of making everything look unseen.
    #[test]
    fn browse_memory_migrates_full_url_entries() {
        let path = std::env::temp_dir().join(format!(
            "aura-browse-memory-legacy-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let url = "https://w.wallhaven.cc/full/cd/w2.jpg";
        std::fs::write(
            &path,
            format!(r#"{{"seen":["{url}"],"cursors":[]}}"#),
        )
        .unwrap();

        let (loaded_seen, _) = load_browse_memory(&path);
        let _ = std::fs::remove_file(&path);
        assert!(loaded_seen.contains(&remote_seen_key(url)));
        assert!(!loaded_seen.contains(url), "URLs are folded into hashes");
    }

    fn make_entry(dir: &Path, name: &str, width: u32, height: u32, bytes: u64, modified: u64) -> PickerEntry {
        let thumb = dir.join(format!("thumb-{name}.png"));
        image::RgbaImage::from_pixel(4, 4, image::Rgba([20, 40, 60, 255]))
            .save(&thumb)
            .unwrap();
        PickerEntry {
            path: dir.join(format!("wallpaper-{name}")).to_string_lossy().into_owned(),
            name: name.to_string(),
            thumb_path: thumb.to_string_lossy().into_owned(),
            local: false,
            width,
            height,
            bytes,
            modified,
            preview_url: None,
            collection_id: None,
        }
    }

    /// The picker's filter pipeline: search / source / resolution / sort /
    /// favorites all flow into what the grid model serves, and the model
    /// chunks the visible entries into `cols`-wide rows. The decoded
    /// thumbnails come from the on-disk thumbnail PNGs, exactly like the
    /// virtualized ListView asks for them.
    #[test]
    fn picker_grid_model_filters_entries() {
        use slint::Model;

        let dir = std::env::temp_dir().join("aura-picker-filter-test");
        std::fs::create_dir_all(&dir).unwrap();

        let mut remote_large = make_entry(&dir, "aurora.png", 3840, 2160, 4_000_000, 300);
        let mut remote_small = make_entry(&dir, "beach.png", 1280, 720, 120_000, 100);
        let mut local_image = make_entry(&dir, "trip.png", 2560, 1440, 900_000, 200);
        remote_large.local = false;
        remote_small.local = false;
        local_image.local = true;

        let state = test_state(
            vec![remote_large, remote_small, local_image],
            vec![
                dir.join("wallpaper-beach.png").to_string_lossy().into_owned(),
            ],
        );
        let model = GridModel::new(state.clone(), 2);
        let visible_names = || -> Vec<String> {
            let guard = state.lock().unwrap();
            guard
                .row_indices
                .iter()
                .map(|&index| guard.entries[index].name.clone())
                .collect()
        };
        let row_names = |row: usize| -> Vec<String> {
            model
                .row_data(row)
                .unwrap()
                .cells
                .iter()
                .map(|cell| cell.name.to_string())
                .collect()
        };

        // Everything, newest first.
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names(), ["aurora.png", "trip.png", "beach.png"]);
        assert_eq!(model.row_count(), 2, "3 visible entries chunk into 2 rows");
        assert_eq!(row_names(0), ["aurora.png", "trip.png"]);
        assert_eq!(row_names(1), ["beach.png"]);

        // Search narrows by name.
        state.lock().unwrap().filter.search = "beach".into();
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names(), ["beach.png"]);
        assert_eq!(model.row_count(), 1);
        assert_eq!(row_names(0), ["beach.png"]);

        // Favorites-only keeps the single favorited entry.
        state.lock().unwrap().filter.search.clear();
        state.lock().unwrap().filter.favorites_only = true;
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names(), ["beach.png"]);
        assert!(model
            .row_data(0)
            .unwrap()
            .cells
            .iter()
            .all(|cell| cell.favorited));

        // Local-only source filter.
        state.lock().unwrap().filter.favorites_only = false;
        state.lock().unwrap().filter.source_index = 2;
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names(), ["trip.png"]);
        assert!(model.row_data(0).unwrap().cells.iter().all(|cell| cell.local));

        // Minimum resolution of 1440p drops the 720p image but keeps 4K.
        state.lock().unwrap().filter.source_index = 0;
        state.lock().unwrap().filter.min_height = 1440;
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names(), ["aurora.png", "trip.png"]);

        // Sorting by file size puts the 4 MB image first.
        state.lock().unwrap().filter.min_height = 0;
        state.lock().unwrap().filter.sort_index = 5;
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names().first().map(String::as_str), Some("aurora.png"));

        // 最常用: the apply counters lead the sort, never-applied wallpapers
        // trail newest-first.
        {
            let mut guard = state.lock().unwrap();
            guard.filter.sort_index = USAGE_SORT_INDEX;
            let beach = guard
                .entries
                .iter()
                .find(|entry| entry.name == "beach.png")
                .unwrap()
                .path
                .clone();
            guard.usage.insert(beach, (5, 400));
        }
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names(), ["beach.png", "aurora.png", "trip.png"]);

        // No match leaves the model empty.
        state.lock().unwrap().filter.sort_index = 2;
        state.lock().unwrap().filter.search = "no-match".into();
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(model.row_count(), 0);
        assert!(model.row_data(0).is_none());

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Wallpapers stream in a few at a time, so the incremental splice must put
    /// every entry exactly where a full rebuild would — otherwise the grid
    /// would visibly re-order itself while scanning.
    #[test]
    fn picker_streamed_rows_match_full_rebuild() {
        let dir = std::env::temp_dir().join("aura-picker-stream-test");
        std::fs::create_dir_all(&dir).unwrap();

        // Probe arrival order deliberately matches no sort order, and no two
        // entries tie on any sortable field.
        let names = ["zeta.png", "alpha.png", "mid.png", "beta.png"];
        let entries: Vec<PickerEntry> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                make_entry(
                    &dir,
                    name,
                    1920 + i as u32 * 100,
                    1080 + i as u32 * 20,
                    1000 * (i as u64 + 1),
                    500 - i as u64 * 37,
                )
            })
            .collect();
        let visible_names = |state: &Arc<Mutex<PickerState>>| -> Vec<String> {
            let guard = state.lock().unwrap();
            guard
                .row_indices
                .iter()
                .map(|&index| guard.entries[index].name.clone())
                .collect()
        };

        for sort_index in 0..6 {
            let state = test_state(Vec::new(), Vec::new());
            state.lock().unwrap().filter.sort_index = sort_index;

            // Two at a time, like PROGRESS_BATCH does.
            let mut first = true;
            for chunk in entries.chunks(2) {
                merge_batch(&mut state.lock().unwrap(), chunk.to_vec(), first);
                first = false;
            }
            let streamed = visible_names(&state);
            assert_eq!(streamed.len(), entries.len(), "sort {sort_index}");

            rebuild_visible(&mut state.lock().unwrap());
            assert_eq!(
                visible_names(&state),
                streamed,
                "sort {sort_index}: streaming order != rebuild order"
            );
        }

        // A filter applied *during* a scan must not hide the rows that were
        // already spliced under a looser filter, and vice versa: splicing
        // respects the filter active at arrival time.
        let state = test_state(Vec::new(), Vec::new());
        {
            let mut guard = state.lock().unwrap();
            guard.filter.sort_index = 2;
            guard.filter.source_index = 2; // local files only
            for (i, entry) in entries.iter().cloned().enumerate() {
                let mut entry = entry;
                entry.local = entry.name == "mid.png";
                // reset on the first merge so no rows leak from the loop above.
                merge_batch(&mut guard, vec![entry], i == 0);
            }
        }
        let streamed = visible_names(&state);
        assert_eq!(streamed, vec!["mid.png".to_string()]);
        rebuild_visible(&mut state.lock().unwrap());
        assert_eq!(visible_names(&state), streamed);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Dragging a card onto another must move it there, switch the filter to
    /// the manual sort, and keep filter-hidden wallpapers anchored so a drag
    /// under a filter never shuffles what is off screen.
    #[test]
    fn manual_reorder_moves_the_card_and_stores_the_order() {
        let dir = std::env::temp_dir().join("aura-picker-reorder-test");
        std::fs::create_dir_all(&dir).unwrap();
        let entries: Vec<PickerEntry> = ["a.png", "b.png", "c.png", "d.png"]
            .iter()
            .enumerate()
            .map(|(i, name)| make_entry(&dir, name, 1920, 1080, 1000 + i as u64, 400 - i as u64))
            .collect();

        let state = test_state(entries, Vec::new());
        {
            let mut guard = state.lock().unwrap();
            // Visible grid order a..d, matching row_indices 0..4.
            guard.filter.sort_index = 0;
            guard.row_indices = (0..guard.entries.len()).collect();
        }

        // Move the first card onto the third row: it lands at c's position.
        let first_path = state.lock().unwrap().entries[0].path.clone();
        assert!(apply_manual_reorder(
            &mut state.lock().unwrap(),
            &first_path,
            2
        ));
        {
            let guard = state.lock().unwrap();
            assert_eq!(guard.filter.sort_index, MANUAL_SORT_INDEX);
            // apply_manual_reorder only records the dragged order; the grid
            // itself is re-sorted by refresh_cells in the callback.
            let ordered: Vec<String> = guard
                .manual_order
                .iter()
                .map(|path| {
                    guard
                        .entries
                        .iter()
                        .find(|entry| &entry.path == path)
                        .map(|entry| entry.name.to_string())
                        .unwrap_or_default()
                })
                .collect();
            assert_eq!(ordered, ["b.png", "c.png", "a.png", "d.png"]);
        }

        // Dropping a card onto itself changes nothing.
        let second_path = state.lock().unwrap().entries[1].path.clone();
        assert!(!apply_manual_reorder(
            &mut state.lock().unwrap(),
            &second_path,
            1
        ));

        // A drag while only some rows are visible keeps the hidden entries
        // anchored at the back of the stored order instead of interleaving
        // them with the visible rows.
        {
            let mut guard = state.lock().unwrap();
            // The grid order after the move above is b, c, a, d; pretend a
            // filter hides everything except b and d.
            let visible: Vec<usize> = guard
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| matches!(entry.name.as_str(), "b.png" | "d.png"))
                .map(|(index, _)| index)
                .collect();
            guard.row_indices = visible;
            guard.filter.sort_index = 2;
        }
        let d_path = state
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.name == "d.png")
            .unwrap()
            .path
            .clone();
        assert!(apply_manual_reorder(
            &mut state.lock().unwrap(),
            &d_path,
            0
        ));
        let guard = state.lock().unwrap();
        let stored_names: Vec<String> = guard
            .manual_order
            .iter()
            .map(|path| {
                guard
                    .entries
                    .iter()
                    .find(|entry| &entry.path == path)
                    .map(|entry| entry.name.to_string())
                    .unwrap_or_else(|| path.clone())
            })
            .collect();
        assert_eq!(
            stored_names,
            // d was dragged ahead of b; the hidden c and a keep their old
            // relative order at the back.
            ["d.png", "b.png", "c.png", "a.png"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The scan index must round-trip through its JSON file and only answer a
    /// lookup when mtime and size both still match.
    #[test]
    fn scan_index_round_trips_and_validates_files() {
        let dir = std::env::temp_dir().join("aura-picker-index-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("w.png");
        image::RgbaImage::from_pixel(3, 2, image::Rgba([1, 2, 3, 255]))
            .save(&file)
            .unwrap();

        let metadata = std::fs::metadata(&file).unwrap();
        let modified = metadata
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut index: ScanIndex = HashMap::new();
        index.insert(
            file.to_string_lossy().into_owned(),
            ScanIndexEntry {
                mtime: modified,
                len: metadata.len(),
                width: 1920,
                height: 1080,
            },
        );
        save_scan_index(&index);
        let loaded = load_scan_index();
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            scan_index_lookup(&loaded, &file),
            Some((1920, 1080, metadata.len(), modified)),
            "an untouched file is served from the index"
        );

        // Any change to the file invalidates its entry.
        image::RgbaImage::from_pixel(4, 2, image::Rgba([4, 5, 6, 255]))
            .save(&file)
            .unwrap();
        let metadata = std::fs::metadata(&file).unwrap();
        let touched = ScanIndexEntry {
            mtime: modified.wrapping_add(1),
            len: metadata.len(),
            width: 1920,
            height: 1080,
        };
        assert_ne!(
            scan_index_lookup(&HashMap::from([(file.to_string_lossy().into_owned(), touched)]), &file),
            Some((1920, 1080, metadata.len(), modified)),
        );

        // A missing file yields nothing.
        assert_eq!(scan_index_lookup(&loaded, &dir.join("gone.png")), None);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(scan_index_path());
    }

    /// The UI-thread thumbnail cache must stay bounded no matter how many
    /// wallpapers a scan streams past it.
    #[test]
    fn thumb_cache_evicts_beyond_the_cap() {
        let dir = std::env::temp_dir().join("aura-thumb-cache-cap-test");
        std::fs::create_dir_all(&dir).unwrap();
        let key_for = |index: usize| {
            let path = dir.join(format!("thumb-{index}.png"));
            image::RgbaImage::from_pixel(1, 1, image::Rgba([7, 7, 7, 255]))
                .save(&path)
                .unwrap();
            path.to_string_lossy().into_owned()
        };
        for index in 0..THUMB_CACHE_MAX + 10 {
            let key = key_for(index);
            assert!(
                cached_thumbnail(&key).is_some(),
                "cached_thumbnail should decode the thumb from disk"
            );
        }
        THUMB_CACHE.with(|cache| {
            assert_eq!(
                cache.borrow().len(),
                THUMB_CACHE_MAX,
                "the cache must evict down to the cap"
            );
            // The oldest entries were evicted; the newest stay.
            assert!(!cache.borrow().contains_key(&key_for(0)));
            assert!(
                cache
                    .borrow()
                    .contains_key(&key_for(THUMB_CACHE_MAX + 9))
            );
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A portrait source must come out of the thumbnail step with its long
    /// edge capped, not its width — that is what keeps portrait wallpapers
    /// from costing several times a landscape one in decoded memory.
    #[test]
    fn thumbnail_fits_the_long_edge_square() {
        let dir = std::env::temp_dir().join("aura-picker-portrait-test");
        std::fs::create_dir_all(&dir).unwrap();
        let source_path = dir.join("portrait-source.png");
        let source = image::RgbaImage::from_pixel(1080, 1920, image::Rgba([10, 120, 200, 255]));
        source.save(&source_path).unwrap();

        let thumb_path = make_thumbnail(&source_path).expect("cold probe");
        let decoded = image::open(&thumb_path).unwrap();
        let (width, height) = image::GenericImageView::dimensions(&decoded);
        assert!(width.max(height) <= THUMB_LONG_EDGE, "got {width}x{height}");
        assert_eq!((width, height), (144, 256), "aspect ratio preserved");

        // A small source is never upscaled.
        let small_path = dir.join("small-source.png");
        image::RgbaImage::from_pixel(120, 80, image::Rgba([1, 2, 3, 255])).save(&small_path).unwrap();
        let small_thumb = make_thumbnail(&small_path).expect("cold probe");
        let decoded = image::open(&small_thumb).unwrap();
        let (width, height) = image::GenericImageView::dimensions(&decoded);
        assert_eq!((width, height), (120, 80), "small images keep their size");

        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&small_path);
        let _ = std::fs::remove_file(Path::new(&thumb_path));
        let _ = std::fs::remove_file(Path::new(&small_thumb));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn monitor_chip_width_covers_the_widest_label() {
        assert_eq!(monitor_chip_width(&[]), 96.0, "empty input keeps the floor");
        assert_eq!(monitor_chip_width(&[String::new()]), 96.0);

        // A device name is wider than the floor...
        let device = monitor_chip_width(&["LEN160-3.2K".to_string()]);
        assert!(device > 96.0 && device < 140.0, "unexpected width {device}");

        // ...and CJK glyphs occupy a full cell, not an ASCII one.
        assert!(
            monitor_chip_width(&["显示器屏幕名称".to_string()])
                > monitor_chip_width(&["abcdefg".to_string()]),
            "CJK glyphs must not be measured like ASCII"
        );

        // The widest label sets the shared width.
        let mixed = vec!["短".to_string(), "LEN160-3.2K".to_string()];
        assert_eq!(
            monitor_chip_width(&mixed),
            monitor_chip_width(&["LEN160-3.2K".to_string()])
        );
    }

    /// The display chooser must round-trip through the monitor model.
    #[test]
    fn picker_monitor_selection_round_trips() {
        crate::settings::run_slint_test(|| {
            use slint::Model;

            let ui = AuraWindow::new().unwrap();
            let state = test_state(Vec::new(), Vec::new());

            push_monitors(&ui, &state.lock().unwrap());
            assert_eq!(ui.get_monitors().row_count(), 2);
            assert_eq!(ui.get_selected_monitor_count(), 0);

            state.lock().unwrap().monitors = vec![true, true];
            push_monitors(&ui, &state.lock().unwrap());
            assert_eq!(ui.get_selected_monitor_count(), 2);
            assert!(ui.get_monitors().row_data(0).unwrap().selected);

            let _ = ui.hide();
        });
    }

    /// The per-display collection strip must reflect the optimistic records a
    /// manual apply makes — and the main loop repeating the same record must
    /// collapse into the one entry the strip already shows.
    #[test]
    fn monitor_profile_strip_tracks_optimistic_records() {
        crate::settings::run_slint_test(|| {
            use slint::Model;

            let ui = AuraWindow::new().unwrap();
            let state = test_state(Vec::new(), Vec::new());

            // First manual apply on display 1: its row must show the binding.
            record_for_displays(&state.lock().unwrap(), &[], "C:/pics/mountains/a.jpg", Some(0));
            refresh_monitor_profiles(&ui, &state);
            assert_eq!(ui.get_monitor_profiles().row_count(), 2);
            let first = ui.get_monitor_profiles().row_data(0).unwrap();
            assert!(first.bound && first.has_history);
            assert!(
                first.collections.contains("mountains"),
                "collections was {}",
                first.collections
            );

            // The main loop repeating the record must not duplicate anything.
            record_for_displays(&state.lock().unwrap(), &[], "C:/pics/mountains/a.jpg", Some(0));
            refresh_monitor_profiles(&ui, &state);
            let first = ui.get_monitor_profiles().row_data(0).unwrap();
            assert!(first.status.contains("1 次"), "status was {}", first.status);

            // A second wallpaper from the same folder joins the same
            // collection, and display 2 stays untouched.
            record_for_displays(&state.lock().unwrap(), &[], "C:/pics/mountains/b.jpg", Some(0));
            refresh_monitor_profiles(&ui, &state);
            let second = ui.get_monitor_profiles().row_data(1).unwrap();
            assert!(!second.bound && !second.has_history);

            // Unbinding keeps the history; clearing it empties the row.
            aura_core::state::forget_monitor_collections("key-1");
            refresh_monitor_profiles(&ui, &state);
            let first = ui.get_monitor_profiles().row_data(0).unwrap();
            assert!(!first.bound && first.has_history);
            assert!(
                first.collections.is_empty() && first.status.contains("手动更换 2 次"),
                "status was {}",
                first.status
            );

            aura_core::state::clear_monitor_history("key-1");
            refresh_monitor_profiles(&ui, &state);
            let first = ui.get_monitor_profiles().row_data(0).unwrap();
            assert!(!first.bound && !first.has_history);
            assert!(first.status.contains("无手动记录"), "status was {}", first.status);

            let _ = ui.hide();
        });
    }

    /// Shorthand for the combo-box half of a fetch request.
    fn panel(
        query: &str,
        count: i32,
        sorting: i32,
        order: i32,
        top_range: i32,
        atleast: i32,
        colors: i32,
    ) -> PanelSelection {
        PanelSelection {
            query: query.to_string(),
            count,
            sorting,
            order,
            top_range,
            atleast,
            colors,
        }
    }

    /// Every fetch-panel combination must map to a valid Wallhaven query.
    #[test]
    fn fetch_request_maps_panel_controls() {
        let filters = FetchFilters::default();
        let request = build_fetch_request(
            &None,
            &filters,
            panel("  aurora ", 48, 4, 0, 3, 2, 9),
        );

        assert_eq!(request.query.as_deref(), Some("aurora"));
        assert_eq!(request.categories, "general,people,anime");
        assert_eq!(request.purity, "sfw");
        assert_eq!(request.sorting, "favorites");
        assert_eq!(request.top_range, "1M");
        assert_eq!(request.atleast.as_deref(), Some("2560x1440"));
        assert_eq!(request.colors.as_deref(), Some("0066cc"));
        assert!(request.order.is_none(), "descending is the site default");
        assert!(request.ratios.is_none(), "an empty tick group is no filter");
        assert_eq!(request.max_items, 48);

        // Blank query means "no keyword" and the count is clamped.
        let fallback = build_fetch_request(&None, &filters, panel("   ", 5000, 0, 1, 0, 0, 0));
        assert!(fallback.query.is_none());
        assert_eq!(fallback.sorting, "random");
        assert!(fallback.atleast.is_none());
        assert!(fallback.colors.is_none());
        assert!(fallback.order.is_none(), "random has no direction");
        assert_eq!(fallback.max_items, 300, "the panel clamps excessive counts");
    }

    /// Ticking a box must widen or narrow the list it serialises into, and the
    /// panel must never send an empty restriction for a group it left alone.
    #[test]
    fn fetch_filters_toggle_as_multi_select() {
        let mut filters = FetchFilters::default();
        assert_eq!(filters.list(FetchGroup::Purity), "sfw");

        filters.toggle(FetchGroup::Purity, 1);
        filters.toggle(FetchGroup::Purity, 2);
        assert_eq!(filters.list(FetchGroup::Purity), "sfw,sketchy,nsfw");

        filters.toggle(FetchGroup::Categories, 0);
        assert_eq!(filters.list(FetchGroup::Categories), "people,anime");

        filters.toggle(FetchGroup::Ratios, 0);
        filters.toggle(FetchGroup::Ratios, 1);
        assert_eq!(filters.list(FetchGroup::Ratios), "16x9,32x9");

        let request = build_fetch_request(
            &None,
            &filters,
            panel("", 24, 2, 1, 6, 3, 12),
        );
        assert_eq!(request.purity, "sfw,sketchy,nsfw");
        assert_eq!(request.categories, "people,anime");
        assert_eq!(request.ratios.as_deref(), Some("16x9,32x9"));
        assert_eq!(request.sorting, "toplist");
        assert_eq!(request.top_range, "1y");
        assert_eq!(request.atleast.as_deref(), Some("3840x2160"));
        assert_eq!(request.colors.as_deref(), Some("random"));
        assert_eq!(request.order.as_deref(), Some("asc"));
    }

    /// "在浏览器中打开" has to produce the same conditions as the API call,
    /// in the flag form the search page reads.
    #[test]
    fn search_page_url_matches_the_panel_conditions() {
        let mut filters = FetchFilters::default();
        filters.toggle(FetchGroup::Categories, 0);
        filters.toggle(FetchGroup::Purity, 1);
        let request = build_fetch_request(
            &None,
            &filters,
            panel("aurora borealis", 24, 2, 1, 2, 1, 0),
        );

        let url = wallhaven_search_page(&request).unwrap();
        assert!(url.starts_with("https://wallhaven.cc/search?"), "url was {url}");
        assert!(url.contains("q=aurora+borealis"), "url was {url}");
        assert!(url.contains("categories=011"), "url was {url}");
        assert!(url.contains("purity=110"), "url was {url}");
        assert!(url.contains("sorting=toplist"), "url was {url}");
        assert!(url.contains("topRange=1w"), "url was {url}");
        assert!(url.contains("atleast=1920x1080"), "url was {url}");
        assert!(url.contains("order=asc"), "url was {url}");
        assert!(!url.contains("colors="), "url was {url}");
        assert!(url.contains("page=1"), "url was {url}");

        // A non-toplist sort must not leak a ranking window.
        let request = build_fetch_request(&None, &filters, panel("", 24, 1, 0, 2, 0, 0));
        let url = wallhaven_search_page(&request).unwrap();
        assert!(!url.contains("topRange="), "url was {url}");
        assert!(!url.contains("q="), "url was {url}");
    }

    /// Thumbnail generation must work for a real image, both cold (thumb
    /// missing, so we decode the source) and warm (thumb PNG already on disk).
    #[test]
    fn thumbnail_generation_round_trips() {
        let dir = std::env::temp_dir().join("aura-picker-test");
        std::fs::create_dir_all(&dir).unwrap();
        let source_path = dir.join("round-trip-source.png");
        let source = image::RgbaImage::from_pixel(800, 600, image::Rgba([10, 120, 200, 255]));
        source.save(&source_path).unwrap();

        let cold = make_thumbnail(&source_path).expect("cold probe");
        let decoded = image::open(&cold).expect("cold thumb decodes");
        assert_eq!(
            image::GenericImageView::dimensions(&decoded),
            (256, 192),
            "an 800x600 source scales down to the long edge"
        );

        let warm = make_thumbnail(&source_path).expect("warm probe");
        assert_eq!(warm, cold, "warm and cold share the same thumb path");

        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(Path::new(&cold));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
