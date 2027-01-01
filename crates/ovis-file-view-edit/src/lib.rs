#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![doc = include_str!("../README.md")]

pub mod error;
pub mod file_edit;
pub mod file_view;
pub mod js_blank;
pub mod unicode_norm;
pub mod windows_share;

pub use error::{FileEditError, FileViewError};
pub use file_edit::{
    Access, EditableText, LineEndings, MAX_EDITABLE_TEXT_BYTES, MAX_TEXT_SAVE_BODY_BYTES,
    TextSaveHooks, TextSaved, read_capped_text, read_editable_text, read_editable_text_with_hooks,
    save_editable_text, save_editable_text_with_hooks, sha256_hex, text_edit_allowed,
};
pub use file_view::{
    AuthorizedFile, ByteRange, DescriptorStream, EMBED_FILE_BYTES, EMBED_PAGE_BYTES, EMBED_REFS,
    EMBED_TOTAL_BYTES, FILE_POLICY, FileHeaders, FileInfo, FileKind, FileRequest, FileResponse,
    LocatedFile, MediaOwnerKey, PAGE_MEDIA_LIFETIME_MS, PAGE_MEDIA_PATH, PAGE_MEDIA_PER_RENDER,
    PageFileHooks, PageMedia, PageMediaEntry, PageMediaGrant, PageMediaOwner, PageMediaStore,
    PageMediaWatch, PathRules, ResponseBody, STREAM_CHUNK_BYTES, byte_range, cross_site_file_read,
    describe_within, file_headers, file_info, file_info_checked, file_response, find_file,
    forget_page_media, is_html_page, is_page_media_route, keep_page_media, kind_from, locate_file,
    locate_file_in_folder, mime_of, open_authorized, owned_folders, page_media_response,
    page_media_source, page_policy, page_with_local_files, paths_by_name, resolve_file_path,
    resolve_file_path_with, watch_page_media,
};
