pub mod directory;
pub mod rss;
pub mod wallhaven;
pub mod single;

use crate::cache::CacheManager;
use crate::config::{AuraConfig, SourceConfig};
use crate::errors::Result;
use anyhow::Context;
use async_trait::async_trait;
use reqwest::Client;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::time::sleep;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    File,
    Directory,
    Rss,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    File,
    Directory,
    Rss,
    Wallhaven,
}

#[derive(Debug, Clone)]
pub enum ImageLocation {
    Local(PathBuf),
    Rss {
        image_url: String,
        download_dir: PathBuf,
    },
}

#[derive(Debug, Clone)]
pub struct ImageCandidate {
    pub id: String,
    pub origin: Origin,
    pub location: ImageLocation,
    pub mtime: Option<SystemTime>,
    sort_key: String,
}

impl ImageCandidate {
    pub fn local(id: String, origin: Origin, path: PathBuf, mtime: Option<SystemTime>) -> Self {
        let sort_key = path.to_string_lossy().into_owned();
        Self {
            id,
            origin,
            location: ImageLocation::Local(path),
            mtime,
            sort_key,
        }
    }

    pub fn rss(
        id: String,
        image_url: String,
        download_dir: PathBuf,
        mtime: Option<SystemTime>,
    ) -> Self {
        Self {
            id,
            origin: Origin::Rss,
            location: ImageLocation::Rss {
                image_url: image_url.clone(),
                download_dir,
            },
            mtime,
            sort_key: image_url,
        }
    }

    pub fn sort_key(&self) -> &str {
        &self.sort_key
    }

    pub fn display_source(&self) -> String {
        match &self.location {
            ImageLocation::Local(path) => path.display().to_string(),
            ImageLocation::Rss { image_url, .. } => image_url.clone(),
        }
    }

    pub fn is_prefetchable(&self) -> bool {
        matches!(self.location, ImageLocation::Rss { .. })
    }

    /// `true` for wallpapers that live on a local file/directory source,
    /// `false` for anything fetched into the remote cache (RSS, Wallhaven).
    pub fn is_local(&self) -> bool {
        matches!(self.origin, Origin::File | Origin::Directory)
    }

    /// Synchronous local path of the candidate (cached file for RSS, the file
    /// itself for local sources). Used to match a deleted file back to the
    /// rotation pool entry.
    pub fn local_path(&self) -> Result<Option<PathBuf>> {
        match &self.location {
            ImageLocation::Local(path) => Ok(Some(path.clone())),
            ImageLocation::Rss {
                image_url,
                download_dir,
            } => rss::find_cached_image_path(download_dir, image_url),
        }
    }

    /// Local path of the candidate, but **only if the file is already on disk**.
    ///
    /// Purely local: unlike [`Self::resolve_local_path`] this never issues a
    /// network request, so the interactive switch path can use it to stay
    /// instant. `None` means "not fetched yet" — the background prefetch pump
    /// is responsible for filling those in later.
    ///
    /// Prefer [`RemoteCacheIndex`] when checking more than a couple of
    /// candidates: this one lists the download directory on every call.
    #[cfg(test)]
    pub fn cached_local_path(&self) -> Option<PathBuf> {
        let mut index = RemoteCacheIndex::default();
        index.cached_path(self)
    }

    pub async fn resolve_local_path(&self) -> Result<Option<PathBuf>> {
        match &self.location {
            ImageLocation::Local(path) => Ok(Some(path.clone())),
            ImageLocation::Rss {
                image_url,
                download_dir,
            } => rss::resolve_image_path(download_dir, image_url).await,
        }
    }

    pub async fn prefetch(&self) -> Result<()> {
        if let ImageLocation::Rss {
            image_url,
            download_dir,
        } = &self.location
        {
            let _ = rss::resolve_image_path(download_dir, image_url).await?;
        }
        Ok(())
    }

    /// The name the cached file gets when this candidate is downloaded, without
    /// touching the disk: the blake3 hash of the image URL, which is also the
    /// file stem left behind in the picker when the user deletes it.
    ///
    /// `None` for local sources — they are never re-fetched, so there is
    /// nothing to block.
    pub fn cache_key(&self) -> Option<String> {
        match &self.location {
            ImageLocation::Local(_) => None,
            ImageLocation::Rss { image_url, .. } => Some(rss::hash_image_url(image_url)),
        }
    }
}

/// Drop candidates the user already deleted from the picker, keeping the ones
/// that were never blocked. Returns how many were dropped.
pub fn filter_blocked(
    candidates: &mut Vec<ImageCandidate>,
    blocked: &std::collections::HashSet<String>,
) -> usize {
    if blocked.is_empty() {
        return 0;
    }
    let before = candidates.len();
    candidates.retain(|candidate| {
        !candidate
            .cache_key()
            .as_deref()
            .is_some_and(|key| blocked.contains(key))
    });
    before - candidates.len()
}

#[async_trait]
pub trait ImageSource: Send {
    fn name(&self) -> &str;
    fn kind(&self) -> SourceKind;
    async fn refresh(&mut self) -> Result<Vec<ImageCandidate>>;
}

pub fn build_sources(
    config: &AuraConfig,
    cache: Arc<CacheManager>,
) -> Result<Vec<Box<dyn ImageSource>>> {
    let mut sources: Vec<Box<dyn ImageSource>> = Vec::new();

    for source in &config.image.sources {
        match source {
            SourceConfig::File { path } => {
                sources.push(Box::new(single::SingleSource::new(path.clone())));
            }
            SourceConfig::Directory {
                path,
                recursive,
                extensions,
            } => {
                sources.push(Box::new(directory::DirectorySource::new(
                    path.clone(),
                    *recursive,
                    extensions.clone().unwrap_or_default(),
                )));
            }
            SourceConfig::Rss {
                url,
                max_items,
                download_dir,
            } => {
                let dir = if let Some(download_dir) = download_dir {
                    download_dir.clone()
                } else {
                    cache
                        .ensure_remote_source_dir(url)
                        .with_context(|| format!("failed to initialize RSS cache for {url}"))?
                };
                sources.push(Box::new(rss::RssSource::new(url.clone(), *max_items, dir)?));
            }
            SourceConfig::Wallhaven { .. } => {
                let dir = cache
                    .ensure_remote_source_dir("wallhaven")
                    .with_context(|| "failed to initialize Wallhaven cache")?;
                sources.push(Box::new(wallhaven::WallhavenSource::new(source, dir)?));
            }
        }
    }

    Ok(sources)
}

/// Answer "is this candidate already on disk?" for many candidates cheaply.
///
/// Listing a download directory is not free: a queue-wide scan used to cost one
/// listing *per candidate* (146 candidates over a 74-file directory measured
/// ~1.6s on Windows), which is exactly the latency the instant switch is trying
/// to avoid. This snapshots each directory once and answers by hash lookup.
///
/// Purely local: never issues a network request. The snapshot goes stale as the
/// background prefetch lands new files — a later pass simply sees them.
#[derive(Debug, Default)]
pub struct RemoteCacheIndex {
    dirs: HashMap<PathBuf, BTreeMap<String, PathBuf>>,
}

impl RemoteCacheIndex {
    /// Path of `candidate`, or `None` when the file is not on disk (yet).
    pub fn cached_path(&mut self, candidate: &ImageCandidate) -> Option<PathBuf> {
        match &candidate.location {
            ImageLocation::Local(path) => path.is_file().then(|| path.clone()),
            ImageLocation::Rss {
                image_url,
                download_dir,
            } => {
                let files = self
                    .dirs
                    .entry(download_dir.clone())
                    .or_insert_with(|| scan_download_dir(download_dir));
                files.get(&rss::hash_image_url(image_url)).cloned()
            }
        }
    }
}

/// One download directory as `file_stem -> path`, sorted by stem so a hash with
/// two extensions resolves to the same file `find_cached_image_path_by_hash`
/// would have picked.
fn scan_download_dir(dir: &Path) -> BTreeMap<String, PathBuf> {
    let mut files = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return files;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        files
            .entry(stem.to_string())
            .and_modify(|existing: &mut PathBuf| {
                if path < *existing {
                    *existing = path.clone();
                }
            })
            .or_insert(path);
    }

    files
}

/// GET `url` and read the whole body, retrying once on a transport failure.
///
/// Every remote source shares one keep-alive HTTP client. Such a pool
/// occasionally hands back a socket the peer has already closed — a restarted
/// proxy, an idle timeout, a server that just went away — which surfaces as
/// `connection closed before message completed` or `os error 10053`. Without a
/// retry a feed refresh silently loses its wallpapers. A GET is idempotent, so
/// one retry is safe; a real HTTP error status is returned as-is, no retry.
pub(crate) async fn get_bytes_with_retry(
    client: &Client,
    url: &str,
) -> Result<(Vec<u8>, Option<String>)> {
    const ATTEMPTS: usize = 2;
    const RETRY_DELAY: Duration = Duration::from_millis(50);

    let mut last_error: Option<anyhow::Error> = None;

    for attempt in 1..=ATTEMPTS {
        let sent = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("failed request for {url}"));

        let response = match sent {
            Ok(response) => response,
            Err(error) => {
                last_error = Some(error);
                if attempt < ATTEMPTS {
                    log_request_retry(url, &last_error);
                    sleep(RETRY_DELAY).await;
                    continue;
                }
                break;
            }
        };

        // A real HTTP status code (404, 403, ...) will not fix itself.
        let response = response
            .error_for_status()
            .with_context(|| format!("request returned non-success for {url}"))?;

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.to_ascii_lowercase());

        match response.bytes().await {
            Ok(bytes) => return Ok((bytes.to_vec(), content_type)),
            Err(error) => {
                last_error = Some(
                    anyhow::Error::new(error).context(format!("failed reading bytes from {url}")),
                );
                if attempt < ATTEMPTS {
                    log_request_retry(url, &last_error);
                    sleep(RETRY_DELAY).await;
                    continue;
                }
                break;
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("failed request for {url}")))
}

fn log_request_retry(url: &str, last_error: &Option<anyhow::Error>) {
    let error = last_error
        .as_ref()
        .map(|error| error.to_string())
        .unwrap_or_default();
    tracing::debug!(url, error = %error, "request failed, retrying once");
}

pub fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "bmp" | "gif" | "webp"
            )
        })
        .unwrap_or(false)
}

pub fn image_id(prefix: &str, path: &Path) -> String {
    let raw = format!("{prefix}:{}", path.to_string_lossy());
    blake3::hash(raw.as_bytes()).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use tempfile::tempdir;

    fn remote_candidate(url: &str, download_dir: &Path) -> ImageCandidate {
        ImageCandidate::rss("id".to_string(), url.to_string(), download_dir.to_path_buf(), None)
    }

    /// The name a downloaded image gets in the cache.
    fn cached_name(url: &str, ext: &str) -> String {
        format!("{}.{ext}", rss::hash_image_url(url))
    }

    #[test]
    fn cache_index_finds_downloaded_images_by_url_hash() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("rss");
        fs::create_dir_all(&dir).unwrap();

        let cached_url = "https://example.com/cached.jpg";
        fs::write(dir.join(cached_name(cached_url, "jpg")), b"bytes").unwrap();

        let mut index = RemoteCacheIndex::default();
        let found = index.cached_path(&remote_candidate(cached_url, &dir));
        assert_eq!(found, Some(dir.join(cached_name(cached_url, "jpg"))));

        // A candidate that was never downloaded stays "not on disk".
        assert!(index
            .cached_path(&remote_candidate("https://example.com/other.jpg", &dir))
            .is_none());
    }

    #[test]
    fn cache_index_reports_missing_directories_as_empty() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("never-created");

        let mut index = RemoteCacheIndex::default();
        assert!(index
            .cached_path(&remote_candidate("https://example.com/a.jpg", &dir))
            .is_none());
    }

    #[test]
    fn cache_index_prefers_the_same_path_as_the_single_candidate_lookup() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("rss");
        fs::create_dir_all(&dir).unwrap();

        // Same hash, two extensions: both lookups must agree on one of them.
        let url = "https://example.com/dup.png";
        let jpg = dir.join(cached_name(url, "jpg"));
        let png = dir.join(cached_name(url, "png"));
        fs::write(&jpg, b"jpg").unwrap();
        fs::write(&png, b"png").unwrap();

        let candidate = remote_candidate(url, &dir);
        let mut index = RemoteCacheIndex::default();
        assert_eq!(index.cached_path(&candidate), candidate.cached_local_path());
    }

    #[test]
    fn cache_index_checks_local_files_on_disk() {
        let tmp = tempdir().unwrap();
        let image = tmp.path().join("local.png");
        fs::write(&image, b"png").unwrap();

        let mut index = RemoteCacheIndex::default();
        let present = ImageCandidate::local(
            "local".to_string(),
            Origin::Directory,
            image.clone(),
            None,
        );
        assert_eq!(index.cached_path(&present), Some(image));

        let missing = ImageCandidate::local(
            "gone".to_string(),
            Origin::Directory,
            tmp.path().join("gone.png"),
            None,
        );
        assert!(index.cached_path(&missing).is_none());
    }

    /// A wallpaper the user deleted from the picker must not come back on the
    /// next refresh: the blocklist is keyed on the cache file name, which is
    /// the hash of the image URL.
    #[test]
    fn filter_blocked_drops_only_the_blocked_remote_images() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("rss");

        let deleted = "https://example.com/deleted.jpg";
        let kept = "https://example.com/kept.jpg";
        let mut candidates = vec![
            remote_candidate(deleted, &dir),
            remote_candidate(kept, &dir),
            ImageCandidate::local("local".to_string(), Origin::Directory, dir.join("a.png"), None),
        ];
        assert_eq!(
            candidates[0].cache_key().as_deref(),
            Some(rss::hash_image_url(deleted).as_str()),
            "the blocklist key is the cached file stem"
        );
        assert_eq!(candidates[2].cache_key(), None, "local files have no key");

        let blocked = [rss::hash_image_url(deleted)].into_iter().collect();
        assert_eq!(filter_blocked(&mut candidates, &blocked), 1);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].cache_key().as_deref(), Some(rss::hash_image_url(kept).as_str()));

        // An empty blocklist must not touch the pool at all.
        assert_eq!(filter_blocked(&mut candidates, &HashSet::new()), 0);
        assert_eq!(candidates.len(), 2);
    }
}
