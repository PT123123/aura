# Auxiliary RSS feeds

RSS in aura is a **browsing surface, not a source**. The main window has its own
`RSS` tab (`current-tab == 1`) where you pull a feed, look at the pictures, and
only then decide whether it is worth rotating. Wallhaven and local directories
stay the real sources; a feed you never promote changes nothing about rotation.

Code: config parsing in `src/config.rs` (`rssFeeds` → `AuraConfig::rss_feeds`),
the tab in `ui/settings.slint`, the wiring and the preview worker in
`src/rss_browser.rs`, the HCL editing helpers in `src/settings/mod.rs`
(`edit_config`, `append_rss_feed`, `promote_rss_source`, `fill_source_rows`).

## The `rssFeeds` block

A top-level block, separate from `image.sources`:

```hcl
rssFeeds = [
    { url = "https://mrrtt.me/atv", title = "ambient tv", maxItems = 24 }
]
```

| key | required | behaviour |
| --- | --- | --- |
| `url` | yes | must start with `http://` or `https://`, otherwise the entry is dropped with a warning |
| `title` | no | the row label; blank or missing parses as `None` and the row reads （无标题）, the url column always shows the address |
| `maxItems` | no | defaults to 24, clamped to 1…200 — this is a preview list, not a library |
| anything else | — | warned about (`rssFeeds[2].nonsense`) and ignored, the rest of the entry still loads |

One broken entry never takes the file down: each element is parsed leniently, so
a bare `42` in the array is dropped and its neighbours survive. The block is
commented out in the generated default config.

## Preview only — what that actually means

「获取」 downloads the feed's images so thumbnails can be drawn, and that is the
end of it:

- Files go to `%TEMP%\aura-rss-preview` (`std::env::temp_dir()`), named
  `blake3(image_url)` like every remote file, but in a directory **nothing else
  scans** — not the rotation pool, not the remote cache index, not the picker.
- Opening the main window prunes that folder (`prune_preview_dir`, wired into
  `wire_rss_tab`): files older than 7 days are removed, because the folder is a
  throwaway cache and is treated as one.
- Nothing is written to `state.json` (`PersistedState` / `state::BLOCKLIST`), so a
  previewed image can never be counted, blocked, or picked as the next wallpaper.

The only path into rotation is promoting, which writes an explicit
`{ type = "rss", … }` entry into `image.sources`.

The fetch runs on its own OS thread with a current-thread tokio runtime
(`start_preview`), reusing `RssSource` + `resolve_local_path`, and decodes each
thumbnail through `wallpaper_picker::make_thumbnail` on that worker. The UI
thread only ever receives finished RGBA bytes (`publish`), so a slow feed cannot
freeze the window — the same rule the picker's scan follows. Progress goes to
the status line (`已下载 3/24 张…`), the count to the bottom hint row.

## Right-click actions

On a feed row (`ContextMenuArea` per row in a single-column `GridLayout`):

- **加入主要来源** — promote; disabled once the url is already a source, and the
  row then reads 已加入来源.
- **在浏览器打开** — the feed url via `wallpaper_picker::open_link` (URL is
  passed as one argv to `rundll32 url.dll,FileProtocolHandler`, never a shell).
- **移出辅助清单** — deletes the `rssFeeds` entry. One click, no confirmation:
  the list and the downloaded previews are both regenerable.

On a preview card: **在浏览器打开原图** and **把这个订阅源加入主要来源** for the
feed currently fetched (`rss-active-feed`).

`加入`/`移出`/`删除来源` all send `TrayEvent::ReloadSettings` afterwards, so the
running scheduler picks the change up without a restart, and the row lists are
re-read from disk rather than assumed.

## 来源 Sources as a managed list

The settings tab used to show a read-only summary string. It now lists
`image.sources` one row per entry, with **打开地址** / **删除这个来源** on
right-click.

Rows are built from the **raw HCL array**, not from the parsed config
(`fill_source_rows` → `sources_of`), which is what makes row index `N` map
deterministically onto `image.sources[N]` for the delete/open callbacks — and
what lets an entry the parser rejects still appear, as 未知, instead of silently
vanishing from a list the user is about to edit.

**打开地址** resolves per type (`source_target_at`): a local file/directory path
relative to the config file opens in Explorer, an `rss` row opens its url, a
`wallhaven` row opens that query on wallhaven.cc, anything else reports 这一行没有可打开的地址.

One caveat on the wallhaven row: it carries `q` **only**. The settings rows are
built from raw HCL keys, so they cannot reuse the picker's `FetchRequest`, and
re-implementing `normalize_categories` / `normalize_purity` a second time would
be its own widening trap. Use the picker panel's 在浏览器中打开 when you want the
browser to show exactly what aura is about to pull — that one passes every
normalised filter.

## `maxItems` and `max_items`

The wallhaven source has always used the camelCase `maxItems`, and so does
`promote_rss_source`. The `rss` source only ever read `max_items`, so a promoted
feed would have rotated the 1000-item default while the UI claimed 最多 20 项.
`RawSourceConfig::Rss::max_items` now carries `#[serde(alias = "maxItems")]`, so
both spellings parse and hand-written configs keep working.

## Known limitation: writes drop comments

Every write path (the settings form, 加入主要来源, 移出辅助清单, 删除来源) reads
the file into an `hcl::Value`, mutates it, and writes it back with
`hcl::to_string` — which does not preserve comments. This was already true of
「保存设置」 before this tab existed; the right-click actions inherit it. Keep
anything you want to read in `#rssFeeds` form in your own notes, not in the
live file.

## Verification

`cargo test --bin aura`:

- `config::tests::parses_the_auxiliary_rss_feed_block` — title/maxItems defaults
  and clamping, non-http url, unknown key, and a non-object element each warn
  and drop on their own; an absent block means no feeds.
- `config::tests::rss_source_accepts_both_item_key_spellings` — both `max_items`
  and `maxItems` reach `SourceConfig::Rss::max_items` **with no warning**, which
  is what proves the key is recognised rather than ignored as an extra.
- `settings::tests::rss_feed_and_source_edits_survive_the_real_parser` — every
  write is re-read by the parser the main loop uses: an appended feed never
  touches `image.sources`, promoting adds exactly one `Rss` source (and the
  second promote is a no-op), deleting a source row leaves `rssFeeds` intact.
- `settings::tests::source_rows_describe_each_entry_and_point_at_it` — row text
  per source type, relative paths resolved against the config dir, `Unknown` for
  an unrecognised type and for an out-of-range index.

What tests cannot cover: real feeds over the network. The development machine
cannot reach `mrrtt.me` or `wallhaven.cc` without the proxy, so this is the
manual checklist — on the RSS tab, 加入清单 a feed with `maxItems = 8`, press
获取 and watch the progress line, right-click a card and 把这个订阅源加入主要来源,
then confirm the new row in 设置 → 图片来源, that the wallpaper actually rotated
to it, and that `%TEMP%\aura-rss-preview` never showed up in the picker grid.
