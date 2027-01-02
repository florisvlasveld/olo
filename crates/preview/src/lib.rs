//! Previews of every common file format, decoded natively and in process
//! on worker threads: images, SVG, PDF, text and code (coloured by
//! syntax), Markdown and office documents, spreadsheets and CSV, archives
//! and folders, audio (with playback) and video posters, fonts; anything
//! else gets a card. Tracker's Quick Look and the Viewer app are built on
//! them: the decoding here; `kit` (feature `kit`) draws it with
//! olo-kit.

#[cfg(all(test, not(feature = "kit")))]
extern crate olo_kit_base as olo_kit;
#[cfg(test)]
#[path = "../../../tools/dev/test_language.rs"]
mod test_language;

pub mod archive;
pub mod audio;
pub mod bitmap;
pub mod doc;
pub mod edit;
pub mod input;
#[cfg(feature = "kit")]
pub mod kit;
pub mod load;
pub mod media;
pub mod opus;
pub mod pdf;
pub mod pptx;
pub mod slides;
pub mod stretch;
pub mod table;
pub mod text;
pub mod video;

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub use bitmap::Bitmap;
pub use load::{Body, Update};
use olo_kit_base::files::{self, Kind};

/// Show "loading" only if loading takes longer than this.
pub const SLOW: Duration = Duration::from_millis(120);

/// The file being previewed.
#[derive(Debug, Clone)]
pub struct Item {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub kind: Kind,
    /// The icon to show for it (callers may know a better one, e.g. Home).
    pub icon: String,
}

impl Item {
    /// Look `path` up on disk (one stat; call off the UI thread for paths
    /// on slow file systems).
    pub fn stat(path: &Path) -> Option<Item> {
        std::fs::metadata(path).ok().map(|meta| Item::of(path, &meta))
    }

    /// The item at `path`, as `meta` says it is.
    pub fn of(path: &Path, meta: &std::fs::Metadata) -> Item {
        use std::os::unix::fs::PermissionsExt;
        let kind = files::kind_for(path, meta.is_dir(), meta.permissions().mode());
        Item {
            path: path.to_owned(),
            name: path.file_name().map_or_else(|| "/".into(), |n| n.to_string_lossy().into_owned()),
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified: meta.modified().ok(),
            kind,
            icon: kind.icon().into(),
        }
    }
}
