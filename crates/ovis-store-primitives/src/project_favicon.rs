use std::path::Path;

use js_blank::is_js_blank;
use ovis_file_view_edit::find_file;
pub use ovis_file_view_edit::{FileInfo, FileKind, LocatedFile};

use crate::error::StorePrimitivesError;

/// Project icon candidates ordered best-first, matching `FAVICON_CANDIDATES` in `server/project-favicon.ts`.
pub const FAVICON_CANDIDATES: &[&str] = &[
    "favicon.svg",
    "favicon.ico",
    "favicon.png",
    "public/favicon.svg",
    "public/favicon.ico",
    "public/favicon.png",
    "static/favicon.svg",
    "static/favicon.ico",
    "static/favicon.png",
    "app/icon.svg",
    "app/icon.png",
    "app/favicon.ico",
    "src/app/icon.svg",
    "src/app/icon.png",
    "src/app/favicon.ico",
    "public/icon.svg",
    "public/icon.png",
    "public/apple-touch-icon.png",
    "icon.svg",
    "icon.png",
    "build/icon.png",
    "resources/icon.png",
    "assets/icon.png",
    "logo.svg",
    "logo.png",
    "assets/logo.svg",
    "assets/logo.png",
    "public/logo.svg",
    "public/logo.png",
    "src/assets/logo.svg",
    "src/assets/logo.png",
    ".github/logo.svg",
    ".github/logo.png",
];

/// Returns the best image candidate in `root`, or `None`.
///
/// Mirrors `findProjectFavicon(root)` from `server/project-favicon.ts`, directly reusing
/// `ovis_file_view_edit::find_file`. Relative `root` paths yield `None` because no pane
/// working directory is supplied.
pub fn find_project_favicon(root: &str) -> Option<FileInfo> {
    for candidate in FAVICON_CANDIDATES {
        let joined = Path::new(root).join(candidate);
        let joined_str = joined.to_string_lossy();
        if let Some(LocatedFile::Info { info, .. }) =
            find_file(&joined_str, None, || None, |_| false)
            && info.kind == FileKind::Image
        {
            return Some(info);
        }
    }
    None
}

/// Checked variant of [`find_project_favicon`] that rejects blank `root` arguments with
/// [`StorePrimitivesError::InvalidArgument`].
pub fn find_project_favicon_checked(root: &str) -> Result<Option<FileInfo>, StorePrimitivesError> {
    if is_js_blank(root) {
        return Err(StorePrimitivesError::InvalidArgument(
            "project root cannot be empty or whitespace".to_string(),
        ));
    }
    Ok(find_project_favicon(root))
}
