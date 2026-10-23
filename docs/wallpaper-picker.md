# Wallpaper picker

Windows only. The picker is the grid of every wallpaper aura can currently show:
downloaded remote-cache images plus anything found in the user's local
`File`/`Directory` sources. It shares one Slint window (`AuraWindow`) with the
settings form, so opening it never starts a second event loop.

Entry points: tray menu → `选择壁纸`, or the picker tab in the main window.
Code lives in `src/wallpaper_picker.rs`, the UI in `ui/settings.slint`
(`AuraWindow` → picker page).

## What it does

- Search, source filter (all / remote / local), minimum resolution (longest
  edge), sort (name A-Z, name Z-A, newest, oldest, resolution, file size),
  favorites-only toggle.
- Display chooser in the footer, so one image can be applied to any subset of
  monitors; with nothing ticked it applies to the whole desktop.
- Right-click a card for the context menu: apply to a specific display, apply
  everywhere, favorite, reveal in folder, delete. A cache image deletes on one
  click (aura can download it again); a wallpaper from a local source is the
  user's own file and `RemoveWallpaper` calls `std::fs::remove_file`, so that
  one still confirms first. Deleting a cache image also adds its cache key to a
  persistent blocklist, so the next refresh does not hand it straight back — see
  `docs/wallhaven-fetch.md`.
- An inline Wallhaven fetch panel that downloads straight into the shared remote
  cache and re-scans the grid when it finishes. Its filters are multi-select
  tick groups (categories / purity / ratios / formats) with the site's own
  meaning spelled out beside each row, plus combo boxes for sort / direction /
  toplist window / minimum resolution / dominant colour, and a
  `在浏览器中打开` button that opens the same conditions on wallhaven.cc.
- `下一张` advances the rotation without closing the window.
- A per-display collection strip below the chooser. Every manual "apply" writes
  the image into that display's history and moves the image's collection to the
  front of its bindings; rotation then prefers that display's collections and
  falls back to the shared queue when they hold nothing usable. `解绑` stops
  following the collections (history is kept), `清记录` forgets the switches.

## Per-display collections

Each display remembers what the user manually set on it, so screens the user
has personalised keep showing that kind of wallpaper while unbound screens keep
rotating the shared pool. Key facts:

- Identity: displays are keyed on `WallpaperBackend::monitor_ids()` — the
  Windows device path, which survives reboots and re-ordering — with a shared
  `default` key when a backend cannot enumerate displays. Profiles live in the
  state file as `monitor_profiles` (history capped at 60 entries, bindings at
  12 collections, per display).
- Collection ids come from `src/monitor_collections.rs`: a configured directory
  source claims its whole tree (`dir:<root>`, longest root wins), a file source
  is its own collection (`file:<path>`), and everything in a remote download
  cache is one collection per source dir (`remote:<dir>`). Both sides of the
  match — the applied file and the pool candidate — normalise paths the same
  way (case-, separator- and `\\?\`-insensitive), so a binding survives
  canonicalised vs. plain spellings.
- Recording is deliberately duplicated: the picker records the click
  optimistically (so its strip updates immediately, even if shader mode later
  swallows the event) and the main loop repeats it once the wallpaper really
  was applied. `record_monitor_apply` collapses the second record — a repeat of
  the newest path only refreshes its timestamp — mirroring how the picker and
  the main loop both insert the same blocklist key.
- Picking lives in `switch_pass` → `next_for_display`: a bound display draws
  from its collections via `RotationManager::next_matching`, which scans past
  entries it does not want without consuming them, so bound and unbound
  displays share one queue without stealing from each other. A matching but
  not-yet-downloaded candidate is deferred like any other, and a drained
  collection falls back to the shared queue — "prefer the collection", not
  "only the collection".

## Display order (drag to re-order)

The display chips in the `应用到` row are draggable: press a chip, move past
the drag threshold, drop it onto another chip and the whole row re-orders. A
plain click never starts a drag, so toggling the tick still works. Facts that
matter for anyone touching this:

- The order is keyed on the **display name** (`monitor_order` in the state
  file) — that is all the chip carries. Device-path keys stay the identity of
  the per-display profiles; the reorder only permutes the (key, name) pairs,
  so a rename or hot-plug just leaves that display in enumeration order at
  the back. Duplicate names are matched one stored name → first unused pair,
  so keys and names never desync.
- The order is applied wherever the backend's enumeration order reaches the
  user or the rotation: `monitor_identities_for` (hence `switch_pass`'s
  per-display assignment — display 0 of the order gets the first picked
  image), the picker's chip/strip/context-menu lists, and `ApplyWallpaper`
  to-all records.
- Because chips no longer map 1:1 to enumeration indices,
  `TrayEvent::ApplyWallpaperToMonitor` carries the stable device-path **key**,
  and the main loop translates it back into a `set_wallpaper_for_monitor`
  index. Never reintroduce a raw index across that boundary.
- Slint side: `PickerChip` hosts a `DragArea` (payload = the chip label via a
  host `to-transfer` callback, because `data-transfer` is opaque in Slint)
  and a `DropArea` per chip; the drop emits `reorder-monitor(name, target)`
  and Rust splices names, keys and tick state as one unit, mirrors the order
  into `state::MONITOR_ORDER`, and asks the main loop to persist it
  (`TrayEvent::ReorderMonitors`).

## Layout rules

- Top row: title, search, `获取更多…`, `重新扫描`, `下一张`.
- The fetch panel is included with `if root.fetch-panel-open`, **not**
  `visible:`. Slint's box layout never looks at `visible` (`i-slint-core-1.18.1
  /layout.rs` has no `is_visible` check at all), so a hidden element keeps its
  share of the box; `visible:` left a dead band between the top row and the
  filters.
- Same trap one level up, and it took two rounds to kill. Every tab body first
  had `visible:` + `vertical-stretch: 1`, so the hidden tabs each claimed a
  third of the window height and the picker was squeezed into the top band.
  Making the stretch conditional (`root.current-tab == N ? 1 : 0`) was **not**
  enough: `box_layout_info` (`i-slint-core-1.18.1/layout.rs`) computes a cell's
  minimum as the sum of its content's minima, and `layout_items` never shrinks a
  cell below that minimum — `visible: false` and a stretch of 0 included. With
  three tabs in one box, the hidden RSS body (fixed rows plus a
  `min-height: 96px` ScrollView) still reserved ~280px, which is what pushed the
  footer back to mid-screen.
- The pattern that actually works: one host `Rectangle { vertical-stretch: 1 }`
  as the box's only growable cell, with every body inside it at
  `x: 0; y: 0; width: 100%; height: 100%` and `visible: current-tab == N`. A
  Rectangle without a layout has no implicit height, so the host contributes no
  floor of its own, and overlapping bodies reserve nothing when hidden. Still no
  `if` — that would rebuild the ~220 cards on every tab switch.
- The tab bar does not compete for that leftover height: its children pin
  `height: 34px`, and the cross-axis fold takes the *minimum* of the children's
  maxima, so the bar's max is 34px and it can never grow.
- One filter row: source / resolution / sort / favorites-only. No status text.
- Inside the fetch panel the conditional controls (方向, 榜单区间) use `if`, so
  they leave the `HorizontalBox` entirely instead of sitting there invisible
  with a share of the width.
- Grid.
- Bottom of the window, in order: the display chooser (`应用到` + chips + how
  many screens are ticked, with a one-line drag-to-reorder hint under it once
  two or more displays exist) and then the footer (selection, `显示 N / M 张`,
  `应用所选`). All counts and hints live at the bottom; the loading and
  empty-state wording only appears inside the grid area.

## How it fills the grid

Opening the window must not block, so the grid starts empty and fills itself in
progressively:

1. An orchestration thread (never the UI thread) lists the local sources and the
   remote cache in parallel.
2. Every image becomes a `ScanTask` tiered by IO cost: indexed local → indexed
   remote → warm local → warm remote → cold. *Indexed* means the persisted scan
   index (`index.json` next to the thumbnails) still matches the file's mtime
   and size, so the source file is never opened; *warm* means the thumbnail PNG
   already exists in `%TEMP%\aura-wallpaper-thumbs`; *cold* means the source
   must be decoded to produce one. Thumbnails are named `<blake3>.w<edge>.png`
   so a change of size regenerates them and `prune_stale_thumbs` clears the
   old ones.
3. `probe_worker_count()` workers (cores − 1, capped at 8, below normal
   priority) verify or produce a thumbnail fitting a 256px square (longest
   edge). They return only metadata — no pixels; decoding is deferred to the
   grid model.
4. Results are streamed to the UI thread in batches of 6, or after 120ms if a
   batch is only partly full, so a slow cold decode never holds back ready warm
   results. After the scan the index is rewritten for the next open.

## The grid is virtualized

The grid is a `ListView` of `grid-cols`-wide rows over a host-side
`GridModel`. Slint instantiates only the rows in (or near) the viewport, and
`row_data` decodes a row's thumbnails from their PNGs at that moment — so the
decoded pixels held in RAM track what is on screen, not the size of the
library. The FIFO `THUMB_CACHE` (128 entries) keeps neighboring rows warm
across small scrolls and re-filters; a batch merge or a filter change costs one
cheap model reset for the same reason.

## Sorting

The default sort is **最常用**: the main loop records every apply (rotation
switch or manual pick) into per-path usage counters persisted in the state
file, and the grid ranks by count then recency, with never-applied wallpapers
trailing newest-first. The other orders (name, mtime, resolution, size, the
dragged 拖动顺序) remain selectable.

## Performance contract

The picker runs in the same process as the live wallpaper, so anything that
saturates the UI thread freezes the desktop. Four rules are load-bearing:

- **The grid model is never replaced during a scan.** Entries merge into the
  shared `PickerState` and the row model resets; with virtualization the reset
  re-materializes only the handful of visible rows. Replacing the whole
  `ModelRc` per batch used to tear down and rebuild every card 37 times for a
  221-image cache, which stalled the desktop for seconds right after opening
  the picker.
- **No full-size image decoding on the UI thread.** Workers only guarantee the
  256px thumbnail files exist; the grid model decodes those small PNGs on
  demand for visible rows (and never touches the source images).
- **No full-list clones on the hot path.** `PickerState.row_indices` holds
  indices into `entries`, and `entry_order()` is the single source of truth for
  the sort order, so the incremental splice and a full rebuild always agree.
- **Probe workers run at `THREAD_PRIORITY_BELOW_NORMAL`**, so a cold cache cannot
  starve the wallpaper render loop.

`PickerState` must stay `Send` (the scan threads share it through an
`Arc<Mutex<..>>`), which is why the Slint model lives in a thread-local
(`grid_model()`) instead of inside the state.

## What opening the window actually costs

Measured on the development machine (3 displays, ~220 cached wallpapers) with
the ignored timing tests, so the "it sometimes opens slowly" reports have a
baseline to compare against:

| step | cost | where it runs |
| --- | --- | --- |
| `AuraWindow::new()`, first window on a thread | 248ms | UI thread |
| `AuraWindow::new()`, later windows on the same thread | 22-23ms | UI thread |
| `backend.monitor_names()` | 11ms cold, 1.1-1.4ms after | main loop |
| a whole 3-display wallpaper switch | ~30ms | main loop |

Conclusions that shaped the code:

- The 248ms was being paid on **every** open, because each open used to spawn a
  fresh thread and the render backend initializes with the first window of a
  thread. `open_main_window` now posts to one long-lived `aura-ui` thread and
  re-runs the Slint event loop on it (`event_loop_can_be_rerun_on_the_same_thread`
  proves Slint allows that).
- Display enumeration is 1ms, and a switch blocks the main loop for 30ms, so
  neither is worth moving off the main loop. Both stay synchronous.
- `run_main_window` logs `window_build_ms` / `config_ms` / `wiring_ms` at INFO.
  Logs only reach `%LOCALAPPDATA%\aura\aura-debug.log` when the app runs with
  `--debug`, so that is what to ask for when an open feels slow.

## Verification

`cargo test --bin aura` covers the picker:

- `picker_window_filters_entries` — every filter and the counters.
- `picker_streamed_rows_match_full_rebuild` — for each of the six sort orders,
  streaming entries two at a time must end with exactly the rows, in exactly the
  order, a full rebuild produces.
- `picker_monitor_selection_round_trips`, `monitor_chip_width_covers_the_widest_label`,
  `fetch_request_maps_panel_controls`, `fetch_filters_toggle_as_multi_select`,
  `search_page_url_matches_the_panel_conditions`,
  `thumbnail_generation_round_trips`. The Wallhaven side of the panel is listed
  in `docs/wallhaven-fetch.md`.

Two timing tests are `#[ignore]`d because they touch the live desktop — run them
deliberately, and note `event_loop_can_be_rerun_on_the_same_thread` briefly
flashes a real window per round:

```
cargo test --bin aura -- --ignored --nocapture \
  times_window_construction times_monitor_enumeration event_loop_can_be_rerun
```

What no test can cover: the perceived smoothness of opening the picker on a
multi-hundred-image cache while a live wallpaper is animating. That is a manual
check — open the picker and confirm the wallpaper keeps animating, and that the
window appears promptly the second time.
