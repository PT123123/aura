//! The "RSS" tab: an auxiliary feed list that only ever *previews*.
//!
//! RSS used to be a first-class source: putting a feed into `image.sources`
//! meant its images were downloaded into the shared remote cache and rotated
//! onto the desktop, whether or not that was what the user wanted to try first.
//! This tab keeps a separate list (`rssFeeds` in the config file) whose only
//! job is to show what a feed currently holds. Downloaded bytes go to a temp
//! folder that nothing else reads, so promoting a feed into `image.sources` is
//! the single action that makes it part of the rotation.

use aura_core::config::RssFeed;
use aura_core::errors::Result;
use crate::settings::{self, AuraWindow, RssFeedRow, RssPreviewCell};
use aura_core::sources::rss::RssSource;
use aura_core::sources::ImageSource;
use aura_core::tray::TrayEvent;
use anyhow::Context;
use slint::{ComponentHandle, Model, ModelRc, SharedPixelBuffer, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

/// Everything the RSS tab needs from the running app.
pub struct RssContext {
    pub config_path: PathBuf,
    pub reload_tx: UnboundedSender<TrayEvent>,
}

/// One downloaded preview image, still without its Slint image wrapper.
struct PreviewItem {
    image_url: String,
    name: String,
    thumb_rgba: (u32, u32, Vec<u8>),
}

thread_local! {
    static PREVIEW_MODEL: Rc<VecModel<RssPreviewCell>> = Rc::new(VecModel::default());
}

fn preview_model() -> Rc<VecModel<RssPreviewCell>> {
    PREVIEW_MODEL.with(|model| model.clone())
}

/// Drop the downloaded preview thumbnails. They are rebuilt by the next
/// 「获取」, so clearing them when the window closes keeps the persistent UI
/// thread from holding every preview bitmap for the rest of the process.
pub(crate) fn clear_preview_cache() {
    preview_model().clear();
}

/// Folder holding the preview downloads. Lives under the OS temp dir on purpose:
/// it is throwaway, is never scanned by the rotation pool or the picker, and is
/// cheap to blow away.
fn preview_dir() -> PathBuf {
    std::env::temp_dir().join("aura-rss-preview")
}

/// Drop preview files a week old so repeated browsing cannot grow without bound.
fn prune_preview_dir() {
    let dir = preview_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 24 * 60 * 60);
    for entry in entries.flatten() {
        let age_ok = entry
            .path()
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map(|modified| modified > cutoff)
            .unwrap_or(false);
        if !age_ok {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Install the RSS tab's callbacks and fill it from the config on disk.
pub fn wire_rss_tab(ui: &AuraWindow, context: RssContext) {
    let RssContext {
        config_path,
        reload_tx,
    } = context;

    prune_preview_dir();
    ui.set_rss_cells(preview_model().into());
    if let Err(error) = refresh_rss_feeds(ui, &config_path) {
        warn!(error = %error, "failed to load the auxiliary RSS feed list");
    }

    let path = config_path.clone();
    let tx = reload_tx.clone();
    let weak = ui.as_weak();
    ui.on_rss_add_feed(move |url, max_items| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let url = url.trim().to_string();
        if url.is_empty() {
            set_rss_status(&ui, "先填一个订阅地址。");
            return;
        }
        match add_feed(&path, &url, max_items.max(1) as usize) {
            Ok(true) => {
                let _ = tx.send(TrayEvent::ReloadSettings);
                let _ = refresh_rss_feeds(&ui, &path);
                ui.set_rss_new_url("".into());
                set_rss_status(&ui, &format!("已加入辅助清单：{url}"));
            }
            Ok(false) => set_rss_status(&ui, "这个地址已经在辅助清单里了。"),
            Err(error) => {
                warn!(error = %error, "failed to add an RSS feed");
                set_rss_status(&ui, &format!("加入失败：{error:#}"));
            }
        }
    });

    let path = config_path.clone();
    let tx = reload_tx.clone();
    let weak = ui.as_weak();
    ui.on_rss_remove_feed(move |url| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        // Preview bytes are regenerable, so 移出 is a one-click action.
        match remove_feed(&path, &url) {
            Ok(true) => {
                let _ = tx.send(TrayEvent::ReloadSettings);
                let _ = refresh_rss_feeds(&ui, &path);
                if ui.get_rss_active_feed().as_str() == url.as_str() {
                    clear_preview(&ui);
                }
                set_rss_status(&ui, "已从辅助清单移出。");
            }
            Ok(false) => set_rss_status(&ui, "没找到这个订阅源。"),
            Err(error) => {
                warn!(error = %error, "failed to remove an RSS feed");
                set_rss_status(&ui, &format!("移出失败：{error:#}"));
            }
        }
    });

    let path = config_path.clone();
    let tx = reload_tx.clone();
    let weak = ui.as_weak();
    ui.on_rss_promote_feed(move |url| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if url.is_empty() {
            set_rss_status(&ui, "还没有选订阅源。");
            return;
        }
        let max_items = feed_max_items(&path, &url);
        match settings::promote_rss_source(&path, &url, max_items) {
            Ok(true) => {
                // The main loop has to rebuild its pool before the new source
                // contributes anything.
                let _ = tx.send(TrayEvent::ReloadSettings);
                let _ = refresh_rss_feeds(&ui, &path);
                set_rss_status(&ui, "已加入 image.sources，之后会参与自动轮换。");
            }
            Ok(false) => {
                let _ = refresh_rss_feeds(&ui, &path);
                set_rss_status(&ui, "这个订阅源已经在主要来源里了。");
            }
            Err(error) => {
                warn!(error = %error, "failed to promote an RSS feed");
                set_rss_status(&ui, &format!("加入主要来源失败：{error:#}"));
            }
        }
    });

    let path = config_path.clone();
    let weak = ui.as_weak();
    ui.on_rss_fetch_feed(move |url| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let Some(feed) = feed_from_disk(&path, &url) else {
            set_rss_status(&ui, "这个订阅源不在辅助清单里。");
            return;
        };
        start_preview(ui.as_weak(), feed);
    });

    let weak = ui.as_weak();
    ui.on_rss_open_link(move |url| {
        if let Err(error) = crate::wallpaper_picker::open_link(&url) {
            if let Some(ui) = weak.upgrade() {
                set_rss_status(&ui, &format!("打开失败：{error:#}"));
            }
        }
    });
}

/// Re-read `rssFeeds` and `image.sources` and push both into the tab.
pub fn refresh_rss_feeds(ui: &AuraWindow, config_path: &Path) -> Result<()> {
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("failed to read config file {}", config_path.display()))?;
    let loaded = aura_core::config::parse_from_str_with_warnings(&text, config_path)?;
    let promoted = settings::rss_source_urls(config_path)?.into_iter().collect();
    set_feed_rows(ui, &loaded.config.rss_feeds, &promoted);
    Ok(())
}

fn set_feed_rows(ui: &AuraWindow, feeds: &[RssFeed], promoted: &std::collections::HashSet<String>) {
    let rows = feeds
        .iter()
        .map(|feed| RssFeedRow {
            url: feed.url.as_str().into(),
            title: feed.title.clone().unwrap_or_default().into(),
            detail: format!("最多 {} 项", feed.max_items).into(),
            promoted: promoted.contains(&feed.url),
        })
        .collect::<Vec<_>>();
    ui.set_rss_feeds(ModelRc::from(Rc::new(VecModel::from(rows))));
}

fn feed_max_items(config_path: &Path, url: &str) -> usize {
    feed_from_disk(config_path, url)
        .map(|feed| feed.max_items)
        .unwrap_or(24)
}

fn feed_from_disk(config_path: &Path, url: &str) -> Option<RssFeed> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let loaded = aura_core::config::parse_from_str_with_warnings(&text, config_path).ok()?;
    loaded
        .config
        .rss_feeds
        .into_iter()
        .find(|feed| feed.url == url)
}

fn add_feed(config_path: &Path, url: &str, max_items: usize) -> Result<bool> {
    let url = url.to_string();
    settings::edit_config(config_path, move |root| {
        settings::append_rss_feed(root, &url, max_items)
    })
}

fn remove_feed(config_path: &Path, url: &str) -> Result<bool> {
    let url = url.to_string();
    settings::edit_config(config_path, move |root| settings::remove_rss_feed(root, &url))
}

fn set_rss_status(ui: &AuraWindow, status: &str) {
    ui.set_rss_status(status.into());
}

fn clear_preview(ui: &AuraWindow) {
    preview_model().clear();
    ui.set_rss_active_feed("".into());
}

/// Download the feed into the temp preview folder and stream thumbnails in.
fn start_preview(weak: slint::Weak<AuraWindow>, feed: RssFeed) {
    let model = preview_model();
    model.clear();
    if let Some(ui) = weak.upgrade() {
        ui.set_rss_busy(true);
        ui.set_rss_active_feed(feed.url.clone().into());
        set_rss_status(&ui, "正在读取订阅源…");
    }

    thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                finish(&weak, false, format!("无法启动下载运行时：{error}"));
                return;
            }
        };

        let dir = preview_dir();
        let outcome: Result<(Vec<PreviewItem>, usize)> = runtime.block_on(async {
            let mut source = RssSource::new(feed.url.clone(), feed.max_items, dir.clone())?;
            let candidates = source.refresh().await?;
            let total = candidates.len();
            let mut items = Vec::new();
            for (index, candidate) in candidates.into_iter().enumerate() {
                let image_url = candidate.display_source();
                let path = match candidate.resolve_local_path().await {
                    Ok(Some(path)) => path,
                    Ok(None) => continue,
                    Err(error) => {
                        warn!(error = %error, url = %image_url, "RSS preview download failed");
                        continue;
                    }
                };
                let Some(thumb_path) = crate::wallpaper_picker::make_thumbnail(&path) else {
                    continue;
                };
                // Decode here on the worker: the preview grid is not
                // virtualized, so the UI thread keeps whatever it is handed.
                let thumb_rgba = match image::open(&thumb_path) {
                    Ok(decoded) => {
                        let rgba8 = decoded.into_rgba8();
                        (rgba8.width(), rgba8.height(), rgba8.into_raw())
                    }
                    Err(error) => {
                        warn!(error = %error, path = %thumb_path, "failed to decode rss preview thumbnail");
                        continue;
                    }
                };
                let name = path
                    .file_stem()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_else(|| image_url.clone());
                items.push(PreviewItem {
                    image_url,
                    name,
                    thumb_rgba,
                });
                let message = format!("已下载 {}/{total} 张…", index + 1);
                finish(&weak, true, message);
            }
            Ok((items, total))
        });

        match outcome {
            Ok((items, total)) => publish(weak, items, total),
            Err(error) => {
                warn!(error = %error, url = %feed.url, "RSS preview failed");
                finish(
                    &weak,
                    false,
                    format!("获取失败：{error:#}（若站点无法直连，请在设置里配置 proxy）"),
                );
            }
        }
    });
}

/// Hand the downloaded previews to the UI thread, then clear the busy flag.
fn publish(weak: slint::Weak<AuraWindow>, items: Vec<PreviewItem>, total: usize) {
    let _ = slint::invoke_from_event_loop(move || {
        let model = preview_model();
        for item in items {
            model.push(RssPreviewCell {
                image_url: item.image_url.into(),
                name: item.name.into(),
                thumb: preview_image(&item.thumb_rgba),
            });
        }
        let added = model.row_count();
        if let Some(ui) = weak.upgrade() {
            ui.set_rss_cells(ModelRc::from(model));
            ui.set_rss_busy(false);
            let status = if added > 0 {
                format!("预览完成，共 {added} 张。")
            } else if total == 0 {
                "这个订阅源里没有图片。".to_string()
            } else {
                format!("{total} 张图都下载失败或解不开。")
            };
            set_rss_status(&ui, &status);
        }
    });
}

/// Build the thumbnail image from the bytes the worker already decoded, so the
/// UI thread never opens a file.
fn preview_image(rgba: &(u32, u32, Vec<u8>)) -> slint::Image {
    let (width, height, buffer) = rgba;
    let mut pixel_buffer = SharedPixelBuffer::<slint::Rgba8Pixel>::new(*width, *height);
    for (destination, source) in pixel_buffer
        .make_mut_slice()
        .iter_mut()
        .zip(buffer.chunks_exact(4))
    {
        *destination = slint::Rgba8Pixel {
            r: source[0],
            g: source[1],
            b: source[2],
            a: source[3],
        };
    }
    slint::Image::from_rgba8(pixel_buffer)
}

fn finish(weak: &slint::Weak<AuraWindow>, busy: bool, status: String) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_rss_busy(busy);
            set_rss_status(&ui, &status);
        }
    });
}
