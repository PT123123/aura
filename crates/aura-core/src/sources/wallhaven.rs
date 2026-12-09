//! Wallhaven image source.
//!
//! Pulls wallpaper candidates from the Wallhaven API
//! (`https://wallhaven.cc/api/v1/search`). Image downloads reuse the RSS
//! download/cache pipeline, so candidates are produced with `Origin::Rss`
//! semantics (remote, prefetchable, hashed cache files).

use crate::config::SourceConfig;
use crate::errors::Result;
use crate::sources::{image_id, ImageCandidate, ImageSource, SourceKind};
use crate::sources::rss::find_cached_image_path;
use anyhow::Context;
use async_trait::async_trait;
use reqwest::Client;
use std::fs;
use std::path::PathBuf;
use url::Url;

const DEFAULT_API_BASE: &str = "https://wallhaven.cc/api/v1";

/// Wallhaven encodes `categories` and `purity` as three-bit flag strings
/// (`1` = include) while the config file and the settings window write human
/// names such as `"general,anime"` or `"sfw"`.
///
/// The API silently ignores a value it cannot parse, which would quietly widen
/// the search to every category or purity instead of failing, so both shapes
/// are normalised into the flag string it actually honours.
fn normalize_flag(raw: &str, known: [&str; 3], default_all: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.len() == 3 && trimmed.chars().all(|flag| flag == '0' || flag == '1') {
        return trimmed.to_string();
    }

    let lowered = trimmed.to_ascii_lowercase();
    let mut flags = [false; 3];
    let mut matched = false;
    for part in lowered.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(index) = known.iter().position(|name| *name == part) {
            flags[index] = true;
            matched = true;
        }
    }

    if !matched {
        // An empty or unrecognised value means "no restriction" for categories
        // but "safe for work" for purity.
        return if default_all { "111" } else { "100" }.to_string();
    }

    flags
        .iter()
        .map(|flag| if *flag { '1' } else { '0' })
        .collect()
}

/// Wallhaven's bit order is general, anime, people: `100` = general,
/// `010` = anime, `001` = people. Getting this order wrong silently flips
/// the categories, e.g. general+anime would be sent as general+people.
pub fn normalize_categories(raw: &str) -> String {
    normalize_flag(raw, ["general", "anime", "people"], true)
}

pub fn normalize_purity(raw: &str) -> String {
    normalize_flag(raw, ["sfw", "sketchy", "nsfw"], false)
}

/// `16:9,32:9` → `16x9,32x9`. Wallhaven spells ratios with a lower-case `x`,
/// while every UI on the site writes them with a colon.
fn normalize_ratios(raw: &str) -> String {
    raw.split(',')
        .map(|part| part.trim().replace([':', '：'], "x"))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

/// `jpg`/`JPG` → `jpeg`; the API only honours the canonical spellings.
fn normalize_formats(raw: &str) -> String {
    raw.split(',')
        .map(|part| {
            let part = part.trim().to_ascii_lowercase();
            match part.as_str() {
                "jpg" => "jpeg".to_string(),
                other => other.to_string(),
            }
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

fn normalized_pair(value: &Option<String>, normalize: fn(&str) -> String) -> Option<String> {
    let value = value.as_deref().map(str::trim).filter(|value| !value.is_empty())?;
    let value = normalize(value);
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// A search result before anything has been downloaded. The preview browser
/// uses these to show a large batch of thumbnails cheaply; only the item the
/// user picks is fetched as a full-size wallpaper.
#[derive(Debug, Clone)]
pub struct WallhavenPreview {
    pub image_url: String,
    pub thumb_url: Option<String>,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct WallhavenSource {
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
    download_dir: PathBuf,
    api_base: String,
    client: Client,
}

impl WallhavenSource {
    pub fn new(source: &SourceConfig, download_dir: PathBuf) -> Result<Self> {
        let (
            query,
            categories,
            purity,
            sorting,
            top_range,
            atleast,
            ratios,
            formats,
            colors,
            order,
            max_items,
            api_key,
        ) = match source {
            SourceConfig::Wallhaven {
                query,
                categories,
                purity,
                sorting,
                top_range,
                atleast,
                ratios,
                formats,
                colors,
                order,
                max_items,
                api_key,
            } => (
                query.clone(),
                categories.clone().unwrap_or_else(|| {
                    "general,people,anime".to_string()
                }),
                purity.clone().unwrap_or_else(|| "sfw".to_string()),
                sorting.clone().unwrap_or_else(|| "date_added".to_string()),
                top_range.clone().unwrap_or_else(|| "1M".to_string()),
                atleast.clone(),
                ratios.clone(),
                formats.clone(),
                colors.clone(),
                order.clone(),
                *max_items,
                api_key.clone(),
            ),
            _ => anyhow::bail!("not a wallhaven source"),
        };

        fs::create_dir_all(&download_dir)
            .with_context(|| format!("failed to create {}", download_dir.display()))?;

        Ok(Self {
            query,
            categories,
            purity,
            sorting,
            top_range,
            atleast,
            ratios,
            formats,
            colors,
            order,
            max_items,
            api_key,
            download_dir,
            api_base: DEFAULT_API_BASE.to_string(),
            client: super::rss::shared_client(),
        })
    }

    #[cfg(test)]
    fn with_api_base(mut self, api_base: &str) -> Self {
        self.api_base = api_base.to_string();
        self
    }

    fn search_url(&self, page: u32) -> Result<Url> {
        let mut url = Url::parse(&format!("{}/search", self.api_base))
            .with_context(|| format!("invalid wallhaven api base {}", self.api_base))?;
        {
            let mut query = url.query_pairs_mut();
            if let Some(q) = &self.query {
                if !q.trim().is_empty() {
                    query.append_pair("q", q.trim());
                }
            }
            query.append_pair("categories", &normalize_categories(&self.categories));
            query.append_pair("purity", &normalize_purity(&self.purity));
            query.append_pair("sorting", &self.sorting);
            if self.sorting == "toplist" && !self.top_range.is_empty() {
                query.append_pair("topRange", &self.top_range);
            }
            if let Some(atleast) = &self.atleast {
                if !atleast.is_empty() {
                    query.append_pair("atleast", atleast);
                }
            }
            if let Some(ratios) = normalized_pair(&self.ratios, normalize_ratios) {
                query.append_pair("ratios", &ratios);
            }
            if let Some(formats) = normalized_pair(&self.formats, normalize_formats) {
                query.append_pair("formats", &formats);
            }
            if let Some(colors) = self
                .colors
                .as_deref()
                .map(str::trim)
                .filter(|colors| !colors.is_empty())
            {
                query.append_pair("colors", colors);
            }
            if let Some(order) = self
                .order
                .as_deref()
                .map(str::trim)
                .filter(|order| *order == "asc")
            {
                // The site defaults to descending and ignores anything else.
                query.append_pair("order", order);
            }
            if let Some(key) = &self.api_key {
                if !key.trim().is_empty() {
                    query.append_pair("apikey", key.trim());
                }
            }
            query.append_pair("page", &page.to_string());
        }
        Ok(url)
    }

    async fn fetch_page(&self, page: u32) -> Result<(Vec<String>, u32)> {
        let url = self.search_url(page)?;
        let (body, _content_type) = super::get_bytes_with_retry(&self.client, url.as_str())
            .await
            .with_context(|| format!("wallhaven request failed (page {page})"))?;

        let json: serde_json::Value = serde_json::from_slice(&body)
            .with_context(|| format!("failed to parse wallhaven response (page {page})"))?;

        let data = json
            .get("data")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let last_page = json
            .get("meta")
            .and_then(|meta| meta.get("last_page"))
            .and_then(|value| value.as_u64())
            .unwrap_or(page as u64)
            .clamp(1, 10_000) as u32;

        let mut urls = Vec::with_capacity(data.len());
        for item in data {
            if let Some(path) = item.get("path").and_then(|value| value.as_str()) {
                if !path.trim().is_empty() {
                    urls.push(path.to_string());
                }
            }
        }
        Ok((urls, last_page))
    }

    async fn fetch_page_previews(&self, page: u32) -> Result<(Vec<WallhavenPreview>, u32)> {
        let url = self.search_url(page)?;
        let (body, _content_type) = super::get_bytes_with_retry(&self.client, url.as_str())
            .await
            .with_context(|| format!("wallhaven request failed (page {page})"))?;

        let json: serde_json::Value = serde_json::from_slice(&body)
            .with_context(|| format!("failed to parse wallhaven response (page {page})"))?;

        let data = json
            .get("data")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let last_page = json
            .get("meta")
            .and_then(|meta| meta.get("last_page"))
            .and_then(|value| value.as_u64())
            .unwrap_or(page as u64)
            .clamp(1, 10_000) as u32;

        let mut previews = Vec::with_capacity(data.len());
        for item in data {
            let Some(image_url) = item
                .get("path")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|path| !path.is_empty())
            else {
                continue;
            };
            // The API nests the resized copies under `thumbs`. The small one
            // (~300 px) is already sharp enough for the grid and keeps a
            // 100-item browse from holding tens of MB of decoded pixels.
            let thumb_url = item
                .get("thumbs")
                .and_then(|thumbs| {
                    thumbs
                        .get("small")
                        .or_else(|| thumbs.get("large"))
                        .or_else(|| thumbs.get("original"))
                })
                .and_then(|value| value.as_str())
                .map(str::to_string)
                .filter(|url| !url.trim().is_empty());
            let (width, height) = item
                .get("resolution")
                .and_then(|value| value.as_str())
                .and_then(|resolution| resolution.split_once('x'))
                .and_then(|(width, height)| {
                    Some((width.trim().parse().ok()?, height.trim().parse().ok()?))
                })
                .unwrap_or((0, 0));
            let bytes = item
                .get("file_size")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            previews.push(WallhavenPreview {
                image_url: image_url.to_string(),
                thumb_url,
                width,
                height,
                bytes,
            });
        }
        Ok((previews, last_page))
    }

    /// Metadata for up to `max_items` search results, including the CDN
    /// thumbnail URL. No full-size image is touched, so a 100-item browse is
    /// a handful of JSON requests plus a pile of ~50 KB previews.
    pub async fn refresh_previews(&self) -> Result<Vec<WallhavenPreview>> {
        Ok(self.refresh_previews_from(1).await?.0)
    }

    /// Like [`Self::refresh_previews`], but starts at `start_page` so a repeated
    /// browse continues where the previous one stopped instead of re-reading
    /// the first page and showing the same wallpapers again.
    ///
    /// Returns the previews and the page the next browse should start at. When
    /// the last page has been reached (or a page beyond it comes back empty),
    /// that next page wraps back to 1.
    pub async fn refresh_previews_from(
        &self,
        start_page: u32,
    ) -> Result<(Vec<WallhavenPreview>, u32)> {
        let mut previews = Vec::new();
        // The same wallpaper can show up again while paging (new uploads push
        // older ones down between requests), so keep one entry per image URL.
        let mut seen = std::collections::HashSet::new();
        let mut page = start_page.max(1);
        loop {
            let (items, last_page) = self.fetch_page_previews(page).await?;
            if items.is_empty() {
                // Past the end: the API keeps reporting a large `last_page`,
                // so stop instead of walking a long tail of empty pages.
                previews.truncate(self.max_items);
                return Ok((previews, 1));
            }
            for preview in items {
                if seen.insert(preview.image_url.clone()) {
                    previews.push(preview);
                }
            }
            if previews.len() >= self.max_items {
                previews.truncate(self.max_items);
                return Ok((previews, page.saturating_add(1)));
            }
            if page >= last_page {
                previews.truncate(self.max_items);
                return Ok((previews, 1));
            }
            page += 1;
        }
    }
}

/// Download one preview thumbnail to `dest` (best effort, no decoding).
pub async fn download_thumbnail_to(url: &str, dest: &std::path::Path) -> Result<()> {
    let client = super::rss::shared_client();
    let (bytes, _content_type) = super::get_bytes_with_retry(&client, url).await?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let temporary = dest.with_extension("part");
    std::fs::write(&temporary, &bytes)
        .with_context(|| format!("failed to write {}", temporary.display()))?;
    std::fs::rename(&temporary, dest)
        .with_context(|| format!("failed to rename {}", dest.display()))?;
    Ok(())
}

#[async_trait]
impl ImageSource for WallhavenSource {
    fn name(&self) -> &str {
        "wallhaven"
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Wallhaven
    }

    async fn refresh(&mut self) -> Result<Vec<ImageCandidate>> {
        let mut candidates = Vec::new();
        let mut page: u32 = 1;

        loop {
            let (urls, last_page) = self.fetch_page(page).await?;
            for image_url in urls {
                let mtime = find_cached_image_path(&self.download_dir, &image_url)?
                    .and_then(|path| fs::metadata(&path).ok())
                    .and_then(|meta| meta.modified().ok());
                candidates.push(ImageCandidate::rss(
                    image_id("wallhaven", &PathBuf::from(&image_url)),
                    image_url,
                    self.download_dir.clone(),
                    mtime,
                ));
                if candidates.len() >= self.max_items {
                    break;
                }
            }

            if candidates.len() >= self.max_items || page >= last_page {
                break;
            }
            page += 1;
        }

        Ok(candidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::ImageSource;
    use crate::sources::rss::test_support::{ResponseSpec, TestServer};

    /// Human-readable config values must reach the API as bit flags, otherwise
    /// Wallhaven ignores them and silently returns every category.
    #[test]
    fn normalises_human_readable_category_and_purity_values() {
        assert_eq!(normalize_categories("general,people,anime"), "111");
        // Wallhaven order is general / anime / people, so "general,anime" is
        // 110 and dropping people must really drop it.
        assert_eq!(normalize_categories("general,anime"), "110");
        assert_eq!(normalize_categories("anime"), "010");
        assert_eq!(normalize_categories("people"), "001");
        assert_eq!(normalize_categories("general,people"), "101");
        assert_eq!(
            normalize_categories("unknown-name"),
            "111",
            "unknown names fall back to all"
        );
        assert_eq!(normalize_categories(""), "111");
        assert_eq!(normalize_categories("111"), "111");
        assert_eq!(normalize_categories("001"), "001");

        assert_eq!(normalize_purity("sfw"), "100");
        assert_eq!(normalize_purity("sfw,sketchy"), "110");
        assert_eq!(normalize_purity("sketchy,nsfw"), "011");
        assert_eq!(normalize_purity(""), "100", "an empty purity stays safe for work");
        assert_eq!(normalize_purity("110"), "110");
    }

    /// The search URL must carry the normalised flags.
    #[test]
    fn search_url_uses_normalised_flags() {
        let source = WallhavenSource::new(&wallhaven_config(), PathBuf::from("wh")).unwrap();
        let url = source.search_url(3).unwrap().to_string();

        assert!(url.contains("categories=111"), "url was {url}");
        assert!(url.contains("purity=100"), "url was {url}");
        assert!(url.contains("page=3"), "url was {url}");
    }

    fn wallhaven_config() -> SourceConfig {
        SourceConfig::Wallhaven {
            query: Some("aurora".to_string()),
            categories: None,
            purity: None,
            sorting: Some("toplist".to_string()),
            top_range: Some("1M".to_string()),
            atleast: Some("1920x1080".to_string()),
            ratios: None,
            formats: None,
            colors: None,
            order: None,
            max_items: 5,
            api_key: None,
        }
    }

    /// The extra site parameters must reach the URL in Wallhaven's own
    /// spelling, and be left out entirely when unset.
    #[test]
    fn search_url_carries_ratios_formats_colors_and_order() {
        let source = WallhavenSource {
            ratios: Some("16:9, 9:16".to_string()),
            formats: Some("jpg,png".to_string()),
            colors: Some("0066cc".to_string()),
            order: Some("asc".to_string()),
            ..WallhavenSource::new(&wallhaven_config(), PathBuf::from("wh")).unwrap()
        };
        let url = source.search_url(1).unwrap().to_string();

        assert!(url.contains("ratios=16x9%2C9x16"), "url was {url}");
        assert!(url.contains("formats=jpeg%2Cpng"), "url was {url}");
        assert!(url.contains("colors=0066cc"), "url was {url}");
        assert!(url.contains("order=asc"), "url was {url}");

        let plain = WallhavenSource::new(&wallhaven_config(), PathBuf::from("wh"))
            .unwrap()
            .search_url(1)
            .unwrap()
            .to_string();
        for absent in ["ratios=", "formats=", "colors=", "order="] {
            assert!(!plain.contains(absent), "{absent} leaked into {plain}");
        }
    }

    #[test]
    fn ratio_and_format_normalisers_match_the_site_spelling() {
        assert_eq!(normalize_ratios("16:9,32：9"), "16x9,32x9");
        assert_eq!(normalize_ratios(" 16x9 ,, "), "16x9");
        assert_eq!(normalize_formats("JPG, webp"), "jpeg,webp");
        assert_eq!(normalized_pair(&Some("  ".to_string()), normalize_ratios), None);
    }

    fn json_page(total: usize) -> String {
        let mut items = Vec::new();
        for index in 0..total {
            items.push(format!(
                r#"{{"id":"w{index}","path":"https://w.wallhaven.cc/full/ab/w{index}.jpg","thumbs":{{"large":"https://thumbs.wallhaven.cc/qs/w{index}.jpg"}},"resolution":"1920x1080","file_size":12345}}"#
            ));
        }
        format!(
            r#"{{"data":[{}],"meta":{{"last_page":1}}}}"#,
            items.join(",")
        )
    }

    #[tokio::test]
    async fn refresh_fetches_candidates_from_api_and_does_not_download_images() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = WallhavenSource::new(&wallhaven_config(), tmp.path().join("wh"))
            .unwrap()
            .with_api_base(&server.url(""));
        let search_path = {
            let url = source.search_url(1).unwrap();
            let mut full = url.path().to_string();
            if let Some(query) = url.query() {
                full.push('?');
                full.push_str(query);
            }
            full
        };
        server.set_response(
            &search_path,
            ResponseSpec::ok("application/json", json_page(4).into_bytes()),
        );

        let mut source = source;
        let candidates = source.refresh().await.unwrap();

        assert_eq!(candidates.len(), 4);
        assert!(server.hits(&search_path) >= 1);
        for candidate in &candidates {
            assert_eq!(candidate.origin, crate::sources::Origin::Rss);
            assert!(!candidate.id.is_empty());
        }
    }

    #[tokio::test]
    async fn refresh_previews_deduplicates_across_pages() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let mut source = WallhavenSource::new(&wallhaven_config(), tmp.path().join("wh"))
            .unwrap()
            .with_api_base(&server.url(""));
        // Ask for more than one page supplies so the loop keeps paging.
        source.max_items = 10;

        let json_items = |ids: &[usize], last_page: u32| {
            let items: Vec<String> = ids
                .iter()
                .map(|index| {
                    format!(
                        r#"{{"id":"w{index}","path":"https://w.wallhaven.cc/full/ab/w{index}.jpg","thumbs":{{"small":"https://thumbs.wallhaven.cc/qs/w{index}.jpg"}},"resolution":"1920x1080","file_size":12345}}"#
                    )
                })
                .collect();
            format!(
                r#"{{"data":[{}],"meta":{{"last_page":{last_page}}}}}"#,
                items.join(",")
            )
        };
        let search_path = |page: u32| {
            let url = source.search_url(page).unwrap();
            let mut full = url.path().to_string();
            if let Some(query) = url.query() {
                full.push('?');
                full.push_str(query);
            }
            full
        };
        // The second page repeats 2 and 3, which new uploads can push down
        // while the user is browsing.
        server.set_response(
            &search_path(1),
            ResponseSpec::ok("application/json", json_items(&[0, 1, 2, 3], 2).into_bytes()),
        );
        server.set_response(
            &search_path(2),
            ResponseSpec::ok("application/json", json_items(&[2, 3, 4, 5], 2).into_bytes()),
        );

        let previews = source.refresh_previews().await.unwrap();
        let urls: Vec<&str> = previews
            .iter()
            .map(|preview| preview.image_url.as_str())
            .collect();
        assert_eq!(urls.len(), 6);
        let unique: std::collections::HashSet<&&str> = urls.iter().collect();
        assert_eq!(unique.len(), urls.len(), "duplicate previews: {urls:?}");
    }

    #[tokio::test]
    async fn refresh_previews_from_never_rereads_page_one() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let mut source = WallhavenSource::new(&wallhaven_config(), tmp.path().join("wh"))
            .unwrap()
            .with_api_base(&server.url(""));
        source.max_items = 4;

        let json_items = |ids: &[usize], last_page: u32| {
            let items: Vec<String> = ids
                .iter()
                .map(|index| {
                    format!(
                        r#"{{"id":"w{index}","path":"https://w.wallhaven.cc/full/ab/w{index}.jpg","thumbs":{{"small":"https://thumbs.wallhaven.cc/qs/w{index}.jpg"}},"resolution":"1920x1080","file_size":12345}}"#
                    )
                })
                .collect();
            format!(
                r#"{{"data":[{}],"meta":{{"last_page":{last_page}}}}}"#,
                items.join(",")
            )
        };
        let search_path = |page: u32| {
            let url = source.search_url(page).unwrap();
            let mut full = url.path().to_string();
            if let Some(query) = url.query() {
                full.push('?');
                full.push_str(query);
            }
            full
        };
        server.set_response(
            &search_path(1),
            ResponseSpec::ok("application/json", json_items(&[0, 1, 2, 3], 3).into_bytes()),
        );
        server.set_response(
            &search_path(2),
            ResponseSpec::ok("application/json", json_items(&[4, 5, 6, 7], 3).into_bytes()),
        );

        // A second browse of the same search resumes at page 2.
        let (previews, next_page) = source.refresh_previews_from(2).await.unwrap();
        let urls: Vec<&str> = previews
            .iter()
            .map(|preview| preview.image_url.as_str())
            .collect();
        assert_eq!(urls.len(), 4);
        assert!(urls.iter().all(|url| !url.contains("w0.jpg")), "{urls:?}");
        assert_eq!(next_page, 3);
        assert_eq!(
            server.hits(&search_path(1)),
            0,
            "resuming must not re-read page 1"
        );
    }

    #[tokio::test]
    async fn refresh_previews_returns_thumbnails_without_touching_originals() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = WallhavenSource::new(&wallhaven_config(), tmp.path().join("wh"))
            .unwrap()
            .with_api_base(&server.url(""));
        let search_path = {
            let url = source.search_url(1).unwrap();
            let mut full = url.path().to_string();
            if let Some(query) = url.query() {
                full.push('?');
                full.push_str(query);
            }
            full
        };
        server.set_response(
            &search_path,
            ResponseSpec::ok("application/json", json_page(4).into_bytes()),
        );

        let source = source;
        let previews = source.refresh_previews().await.unwrap();

        assert_eq!(previews.len(), 4);
        assert_eq!(previews[0].width, 1920);
        assert_eq!(previews[0].height, 1080);
        assert!(previews[0].thumb_url.as_deref().unwrap().contains("thumbs"));
        assert!(previews[0].image_url.contains("/full/"));
        // Only the metadata endpoint may be requested; preview browsing must
        // never pull a full-size wallpaper.
        assert_eq!(server.hits("/full/"), 0);
    }

    #[tokio::test]
    async fn refresh_honours_max_items() {
        let server = TestServer::start();
        let tmp = tempfile::tempdir().unwrap();
        let source = WallhavenSource::new(&wallhaven_config(), tmp.path().join("wh"))
            .unwrap()
            .with_api_base(&server.url(""));
        let search_path = {
            let url = source.search_url(1).unwrap();
            let mut full = url.path().to_string();
            if let Some(query) = url.query() {
                full.push('?');
                full.push_str(query);
            }
            full
        };
        server.set_response(
            &search_path,
            ResponseSpec::ok("application/json", json_page(24).into_bytes()),
        );

        let mut source = source;
        // max_items = 5, page supplies 24 -> only 5 kept
        let candidates = source.refresh().await.unwrap();
        assert_eq!(candidates.len(), 5);
    }

    #[test]
    fn search_url_includes_all_parameters() {
        let source = WallhavenSource::new(&wallhaven_config(), PathBuf::from("C:/tmp/wh")).unwrap();
        let url = source.search_url(2).unwrap();
        let params: std::collections::HashMap<String, String> =
            url.query_pairs().into_owned().collect();
        assert_eq!(params.get("q").map(String::as_str), Some("aurora"));
        // Wallhaven only honours the bit-flag form, so the human-readable
        // config values are normalised before they reach the query string.
        assert_eq!(params.get("categories").map(String::as_str), Some("111"));
        assert_eq!(params.get("purity").map(String::as_str), Some("100"));
        assert_eq!(params.get("sorting").map(String::as_str), Some("toplist"));
        assert_eq!(params.get("topRange").map(String::as_str), Some("1M"));
        assert_eq!(params.get("atleast").map(String::as_str), Some("1920x1080"));
        assert_eq!(params.get("page").map(String::as_str), Some("2"));
        assert!(!params.contains_key("apikey"));
    }
}
