# Wallhaven fetching

Two things talk to wallhaven.cc:

- **The source in `aura.hcl`** (`type = "wallhaven"`), refreshed on
  `remoteUpdateTimer` by the scheduler and editable from the settings tab
  (`src/settings/mod.rs` writes the entry back).
- **The picker's fetch panel** (`src/wallpaper_picker.rs` → `spawn_fetch`), which
  builds the same `SourceConfig::Wallhaven` from the panel controls, downloads
  into the shared remote cache and re-scans the grid.

Both end up in `src/sources/wallhaven.rs`, which calls
`https://wallhaven.cc/api/v1/search` and hands the results to the RSS download /
cache pipeline (so cached files are named `blake3(image_url)`).

The HTTP client is `rss::shared_client()`, so `proxy = "http://127.0.0.1:10809"`
in `aura.hcl` (or `HTTPS_PROXY`) applies to the panel fetch, the scheduled
refresh and the "在浏览器中打开" URL equally. Without a reachable wallhaven.cc
nothing here works — the failures surface as the panel status text, not a crash.

## Parameters

| key (`aura.hcl`) | values | notes |
| --- | --- | --- |
| `query` | free text | wallhaven tags/search terms; Chinese labels such as 风景 must be written as English tags |
| `categories` | `general`, `people`, `anime` (comma list) or `111` | general = landscapes / photography / digital art, people = real persons, anime = 2D |
| `purity` | `sfw`, `sketchy`, `nsfw` (comma list) or `100` | see below |
| `sorting` | `date_added` \| `relevance` \| `random` \| `views` \| `favorites` \| `toplist` | |
| `order` | `desc` (default) \| `asc` | the API only honours `asc`; anything else means newest-first |
| `topRange` | `1d` `3d` `1w` `1M` `3M` `6M` `1y` | only with `sorting = "toplist"` |
| `atleast` | `1920x1080` | minimum resolution (`atmost` exists on the site but aura does not expose it yet) |
| `ratios` | `16x9,32x9` | spelled with `x`, **not** a colon |
| `formats` | `jpeg,png,webp` | `jpg` is not accepted |
| `colors` | `0066cc` … or `random` | dominant colour, hex without `#` |
| `maxItems` | 1…1000 | how many candidates one refresh may take |
| `apiKey` | wallhaven.cc API key | required for `nsfw` |

### 纯度 (purity) is the content rating, not the art quality

- **SFW** — safe for work, everything is fine to see at work.
- **Sketchy** — borderline: suggestive /性感 but not explicit.
- **NSFW** — adult content. Wallhaven only returns it when the request carries an
  `apiKey` **and** that account has "Show adult content" enabled on the site, so
  ticking 成人 with no key looks like "the search returned nothing".

The panel labels each of these inline, and the settings tab spells out the same
three lines, because 纯度 alone says nothing.

## The silent-widening trap

`/api/v1/search` **ignores a value it cannot parse** instead of erroring. So
`categories = "通用"` or `ratios = "16:9"` would not fail — it would quietly drop
the restriction and search everything. That is why `WallhavenSource::new` keeps
the config strings and `search_url` normalises them on the way out:

- `normalize_categories` / `normalize_purity` → the three-bit flag form
  (`general,anime` → `101`); unrecognised or empty categories means all three,
  empty purity means `sfw`.
- `normalize_ratios` → `:` / `：` become `x`.
- `normalize_formats` → `jpg` becomes `jpeg`, case folded.
- `order` is only appended when it is exactly `asc`.

Anything the settings page writes into the free-text fields (`ratios`,
`formats`, `colors`) is stored **verbatim** so editing a source cannot silently
discard a restriction; an empty field means the key is not written at all, which
is the only way to express "no filter".

## 在浏览器中打开

`wallhaven_search_page` turns the same `FetchRequest` into a
`https://wallhaven.cc/search?...` URL — same normalised flags, `page=1`, and
`topRange` only for a toplist sort — so the website shows exactly what aura is
about to pull. It is opened with `rundll32 url.dll,FileProtocolHandler <url>`
(macOS `open`, Linux `xdg-open`), passing the URL as one argv, so nothing ever
reaches a shell.

## The blocklist (deleted wallpapers stay deleted)

Deleting a card from the picker used to be undone by the next refresh: the URL is
still in the source's results and the prefetch pump downloaded straight back what
the user cleared.

- The delete handler derives the key from the file it removes: the cached file
  stem, which for a remote image **is** `blake3(image_url)`
  (`state::cache_key_of`, which only accepts a 64-char hex stem so a local
  photo's name never injects a meaningless key).
- `state::BLOCKLIST` is a process-wide set; `block_cache_key` inserts eagerly on
  the UI thread so the very next scan is already covered, and the main loop
  persists it to `state.json` as `blocked_cache_keys`.
- `sources::filter_blocked` drops blocked candidates in **both** paths that can
  add images: `refresh_sources_filtered` (scheduled refresh) and `spawn_fetch`
  (the panel). The panel status reports `跳过了 N 张你删过的`.
- `spawn_scan` drops blocked files while listing the remote cache, so an image
  whose download finished *after* the delete still cannot reappear in the grid.
- The settings tab shows the count and a 清空屏蔽名单 button.

Known limits worth stating up front:

- Clearing the list does **not** force an immediate remote refresh — the
  scheduler is tick-driven, so those images come back at the next source refresh
  or on restart.
- `state.json` is plain text, so the blocklist is a list of URL hashes, not
  keywords. Anyone reading it sees hashes.

## Verification

`cargo test --bin aura` covers the plumbing:

- `sources::wallhaven::tests::search_url_uses_normalised_flags`,
  `search_url_carries_ratios_formats_colors_and_order`,
  `ratio_and_format_normalisers_match_the_site_spelling`,
  `normalises_human_readable_category_and_purity_values`,
  `search_url_includes_all_parameters`.
- `wallpaper_picker::tests::fetch_request_maps_panel_controls`,
  `fetch_filters_toggle_as_multi_select`,
  `search_page_url_matches_the_panel_conditions`.
- `state::tests::blocked_keys_round_trip_through_the_state_file`,
  `cache_key_of_accepts_only_blake3_stems`,
  `block_and_clear_track_the_global_set` (one test on purpose: two parallel
  tests mutating one static set would race).
- `sources::tests::filter_blocked_drops_only_the_blocked_remote_images`,
  `config::tests::parses_wallhaven_site_filters`,
  `settings::tests::wallhaven_save_writes_entry_when_enabled`.

What no test can cover: whether wallhaven.cc itself accepts the query (the
development machine cannot reach it), and whether the panel's tick boxes feel
like the multi-select the user asked for. That is a manual check — pull once
with 动漫 unticked and 32:9 ticked, delete two results, reopen the picker and
run 开始拉取 again, then confirm the deleted pair stays gone.
