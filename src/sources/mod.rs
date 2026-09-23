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
    pub fn cached_local_path(&self) -> Option<PathBuf> {
        match &self.location {
            ImageLocation::Local(path) => path.is_file().then(|| path.clone()),
            ImageLocation::Rss {
                image_url,
                download_dir,
            } => {
                let path = rss::find_cached_image_path(download_dir, image_url)
                    .ok()
                    .flatten()?;
                path.is_file().then_some(path)
            }
        }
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

pub fn is_supported_image(path: &Path) -> bool {    path.extension()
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
