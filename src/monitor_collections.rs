//! Per-display wallpaper collections.
//!
//! When the user manually applies a wallpaper to one display, that display
//! remembers the "collection" the image came from and prefers those images
//! during automatic rotation. A collection is the group a wallpaper naturally
//! belongs to:
//!
//! - a configured directory source (`dir:<root>`), or, for a file outside any
//!   source, the folder it sits in,
//! - a configured single-file source (`file:<path>`),
//! - the remote download cache of one online source (`remote:<cache dir>`),
//!   which covers Wallhaven and RSS downloads alike.
//!
//! The id is a string so it can be persisted in the state file and matched
//! against candidates years later. Path comparison is normalised (lower-cased,
//! forward slashes, no `\\?\` prefix) because Windows does not guarantee one
//! spelling of the same location.

use crate::config::SourceConfig;
use crate::sources::{ImageCandidate, ImageLocation};
use std::path::Path;

pub const DIR_COLLECTION_PREFIX: &str = "dir:";
pub const FILE_COLLECTION_PREFIX: &str = "file:";
pub const REMOTE_COLLECTION_PREFIX: &str = "remote:";

/// Which collections from `bindings` (if any) contain `candidate`'s image.
///
/// A candidate carries either a plain local path or an RSS location whose
/// download directory *is* the remote cache directory, so both sides of the
/// comparison — an applied file's id and a pool candidate's id — come from the
/// same normalisation.
pub fn candidate_in_collections(
    candidate: &ImageCandidate,
    bindings: &[String],
    sources: &[SourceConfig],
) -> bool {
    if bindings.is_empty() {
        return false;
    }
    let id = collection_id_for_candidate(candidate, sources);
    bindings.iter().any(|bound| bound == &id)
}

/// The collection id of a pool candidate.
pub fn collection_id_for_candidate(
    candidate: &ImageCandidate,
    sources: &[SourceConfig],
) -> String {
    match &candidate.location {
        ImageLocation::Local(path) => collection_id_for_path(path, sources),
        ImageLocation::Rss { download_dir, .. } => {
            format!("{REMOTE_COLLECTION_PREFIX}{}", normalize_path(download_dir))
        }
    }
}

/// The collection id of a concrete image file, the way the picker and the main
/// loop identify a manually applied wallpaper.
///
/// Configured sources claim their whole tree (the longest root wins), because
/// the rotation pool is built per source — an image under `D:\pics` can only
/// ever rotate if `D:\pics` is a source, so `D:\pics` is the meaningful group.
/// Remote cache files (64-hex stems) map to their download directory, matching
/// what an RSS candidate reports for the same file.
pub fn collection_id_for_path(path: &Path, sources: &[SourceConfig]) -> String {
    let normalized = normalize_path(path);
    let parent = path
        .parent()
        .map(normalize_path)
        .unwrap_or_else(|| normalized.clone());

    for source in sources {
        if let SourceConfig::File { path: file } = source {
            if normalize_path(file) == normalized {
                return format!("{FILE_COLLECTION_PREFIX}{normalized}");
            }
        }
    }

    let mut best_root: Option<String> = None;
    for source in sources {
        if let SourceConfig::Directory { path: root, .. } = source {
            let root = normalize_path(root);
            if normalized == root
                || normalized.starts_with(&format!("{root}/"))
                    && best_root.as_ref().is_none_or(|best| root.len() > best.len())
            {
                best_root = Some(root);
            }
        }
    }
    if let Some(root) = best_root {
        return format!("{DIR_COLLECTION_PREFIX}{root}");
    }

    if crate::state::cache_key_of(path).is_some() {
        return format!("{REMOTE_COLLECTION_PREFIX}{parent}");
    }

    format!("{DIR_COLLECTION_PREFIX}{parent}")
}

/// A short human-readable label for a collection id, used by the picker's
/// per-display strip.
pub fn collection_label(id: &str) -> String {
    if let Some(path) = id
        .strip_prefix(FILE_COLLECTION_PREFIX)
        .or_else(|| id.strip_prefix(DIR_COLLECTION_PREFIX))
    {
        let label = path.rsplit('/').find(|segment| !segment.is_empty());
        return match label {
            Some(label) => label.to_string(),
            None => path.to_string(),
        };
    }
    if let Some(path) = id.strip_prefix(REMOTE_COLLECTION_PREFIX) {
        // The remote cache directories are blake3 hashes of the source hint;
        // "在线壁纸" beats a hash in the UI.
        let _ = path;
        return "在线壁纸".to_string();
    }
    id.to_string()
}

/// Normalise a path for stable comparison: absolute, forward slashes, no
/// Windows `\\?\` prefix, no trailing slash, case-folded.
pub fn normalize_path(path: &Path) -> String {
    let mut text = path.to_string_lossy().replace('/', "\\");
    // Canonicalised Windows paths carry the `\\?\` prefix; user-entered ones
    // do not, and both spellings mean the same location.
    if let Some(stripped) = text.strip_prefix(r"\\?\UNC\") {
        text = format!(r"\\{stripped}");
    } else if let Some(stripped) = text.strip_prefix(r"\\?\") {
        text = stripped.to_string();
    }
    let mut text = text.replace('\\', "/");
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    text.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sources() -> Vec<SourceConfig> {
        vec![
            SourceConfig::Directory {
                path: PathBuf::from(r"D:\Pics"),
                recursive: true,
                extensions: None,
            },
            SourceConfig::File {
                path: PathBuf::from(r"C:\wallpapers\one.png"),
            },
        ]
    }

    #[test]
    fn configured_sources_claim_their_tree() {
        let sources = sources();

        assert_eq!(
            collection_id_for_path(Path::new(r"D:\Pics\mountains\a.jpg"), &sources),
            "dir:d:/pics",
            "a directory source claims everything below its root"
        );
        assert_eq!(
            collection_id_for_path(Path::new(r"D:\pics\b.png"), &sources),
            "dir:d:/pics",
            "matching is case- and separator-insensitive"
        );
        assert_eq!(
            collection_id_for_path(Path::new(r"C:\wallpapers\ONE.png"), &sources),
            "file:c:/wallpapers/one.png",
            "a file source is its own singleton collection"
        );

        // Outside every source: the folder the file sits in.
        assert_eq!(
            collection_id_for_path(Path::new(r"E:\elsewhere\a.jpg"), &sources),
            "dir:e:/elsewhere"
        );
    }

    #[test]
    fn remote_cache_files_map_to_their_download_dir() {
        let hex = "0123456789abcdef".repeat(4);
        let path = PathBuf::from(format!(r"C:\cache\remote\{}\{}.jpg", "f".repeat(64), hex));
        assert_eq!(crate::state::cache_key_of(&path).is_some(), true);

        let sources = sources();
        assert_eq!(
            collection_id_for_path(&path, &sources),
            format!("{REMOTE_COLLECTION_PREFIX}c:/cache/remote/{}", "f".repeat(64))
        );

        // The RSS candidate side must produce the very same id for the same
        // download directory, otherwise a binding would never match its pool.
        let candidate = ImageCandidate::rss(
            "id".to_string(),
            "https://example.com/a.jpg".to_string(),
            PathBuf::from(format!(r"C:\Cache\Remote\{}", "f".repeat(64))),
            None,
        );
        assert_eq!(
            collection_id_for_candidate(&candidate, &sources),
            collection_id_for_path(&path, &sources),
            "applied file and pool candidate must agree on the collection"
        );
        assert!(candidate_in_collections(
            &candidate,
            &[collection_id_for_path(&path, &sources)],
            &sources
        ));
    }

    #[test]
    fn canonical_prefixes_and_trailing_slashes_normalise_away() {
        assert_eq!(
            normalize_path(Path::new(r"\\?\D:\Pics\")),
            "d:/pics",
            "canonical prefix and trailing slash must not break the match"
        );
        assert_eq!(
            collection_id_for_path(Path::new(r"\\?\D:\Pics\sub\a.jpg"), &sources()),
            "dir:d:/pics",
            "a canonicalised applied path still maps to its source"
        );
    }

    #[test]
    fn labels_stay_short_and_readable() {
        assert_eq!(collection_label("dir:d:/pics"), "pics");
        assert_eq!(collection_label("file:c:/wallpapers/one.png"), "one.png");
        assert_eq!(collection_label("remote:c:/cache/remote/abcd"), "在线壁纸");
        assert_eq!(collection_label("dir:"), "", "an empty path stays empty");
        assert_eq!(collection_label("unknown"), "unknown");
    }
}
