use std::io::{self, BufRead, Write};

use ovis_file_view_edit::{
    Access, ByteRange, FileEditError, FileInfo, FileKind, LocatedFile, PathRules, byte_range,
    cross_site_file_read, describe_within, file_headers, file_info, kind_from, locate_file,
    locate_file_in_folder, open_authorized, page_media_source, page_with_local_files,
    paths_by_name, read_editable_text, resolve_file_path_with, save_editable_text,
    text_edit_allowed,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    ResolveFilePath {
        raw: String,
        cwd: Option<String>,
        home: Option<String>,
        platform: Option<String>,
    },
    FileInfo {
        path: String,
    },
    KindFrom {
        mime: String,
        head_bytes: Option<Vec<u8>>,
    },
    LocateFile {
        requested: String,
        cwd: Option<String>,
        #[serde(default)]
        any_form: bool,
    },
    LocateFileInFolder {
        requested: String,
        folder: String,
        #[serde(default)]
        any_form: bool,
        #[serde(default = "default_true")]
        walk: bool,
    },
    DescribeWithin {
        path: String,
        within: String,
    },
    PathsByName {
        path: String,
    },
    OpenAuthorized {
        requested: String,
        roots: Vec<String>,
        #[serde(default)]
        hidden: bool,
    },
    ByteRange {
        header: Option<String>,
        #[serde(default)]
        if_range: bool,
        size: u64,
    },
    FileHeaders {
        path: String,
        name: String,
        size: u64,
        mime: String,
        kind: String,
        download: bool,
        page_csp: Option<String>,
    },
    PageMediaSource {
        host: Option<String>,
        secure: bool,
        forwarded_host: Option<String>,
    },
    CrossSiteFileRead {
        sec_fetch_site: Option<String>,
        sec_fetch_mode: Option<String>,
    },
    PageWithLocalFiles {
        path: String,
        within: Option<String>,
    },
    TextEditAllowed {
        access_kind: String,
        via: Option<String>,
        role: Option<String>,
        reason: Option<String>,
        bridge: bool,
        proxied: bool,
    },
    ReadEditableText {
        path: String,
        cwd: String,
    },
    SaveEditableText {
        path: String,
        cwd: String,
        revision: String,
        text: String,
    },
}

const fn default_true() -> bool {
    true
}

#[derive(Serialize)]
struct InfoOut<'a> {
    path: &'a str,
    name: &'a str,
    size: u64,
    mime: &'a str,
    kind: &'static str,
}

fn kind_str(k: FileKind) -> &'static str {
    match k {
        FileKind::Image => "image",
        FileKind::Video => "video",
        FileKind::Audio => "audio",
        FileKind::Pdf => "pdf",
        FileKind::Text => "text",
        FileKind::Binary => "binary",
    }
}

fn parse_kind(s: &str) -> FileKind {
    match s {
        "image" => FileKind::Image,
        "video" => FileKind::Video,
        "audio" => FileKind::Audio,
        "pdf" => FileKind::Pdf,
        "text" => FileKind::Text,
        _ => FileKind::Binary,
    }
}

fn info_to_json(info: &FileInfo) -> Value {
    serde_json::to_value(InfoOut {
        path: &info.path,
        name: &info.name,
        size: info.size,
        mime: &info.mime,
        kind: kind_str(info.kind),
    })
    .unwrap_or(Value::Null)
}

fn located_to_json(loc: Option<LocatedFile>) -> Value {
    match loc {
        None => Value::Null,
        Some(LocatedFile::Info { info, within }) => json!({
            "tag": "info",
            "info": info_to_json(&info),
            "within": within,
        }),
        Some(LocatedFile::Candidates { candidates }) => json!({
            "tag": "candidates",
            "candidates": candidates,
        }),
    }
}

fn edit_err_to_json(err: &FileEditError) -> Value {
    let mut obj = json!({
        "ok": false,
        "status": err.status(),
        "code": err.code(),
    });
    if let Some(rev) = err.revision()
        && let Some(map) = obj.as_object_mut()
    {
        map.insert("revision".to_owned(), Value::String(rev.to_owned()));
    }
    obj
}

fn handle(req: Request) -> Value {
    match req {
        Request::ResolveFilePath {
            raw,
            cwd,
            home,
            platform,
        } => {
            let rules = if platform.as_deref() == Some("win32") {
                PathRules::Win32
            } else {
                PathRules::Posix
            };
            let home_str = home.unwrap_or_else(|| "/home/tester".to_owned());
            let res = resolve_file_path_with(&raw, cwd.as_deref(), rules, &home_str, None);
            json!({ "result": res })
        }
        Request::FileInfo { path } => {
            let res = file_info(&path).map(|i| info_to_json(&i));
            json!({ "result": res })
        }
        Request::KindFrom { mime, head_bytes } => {
            let k = kind_from(&mime, || head_bytes);
            json!({ "result": kind_str(k) })
        }
        Request::LocateFile {
            requested,
            cwd,
            any_form,
        } => {
            let res = locate_file(&requested, cwd.as_deref(), any_form);
            json!({ "result": located_to_json(res) })
        }
        Request::LocateFileInFolder {
            requested,
            folder,
            any_form,
            walk,
        } => {
            let res = locate_file_in_folder(&requested, &folder, any_form, walk);
            json!({ "result": located_to_json(res) })
        }
        Request::DescribeWithin { path, within } => {
            let res = describe_within(&path, &within).map(|(info, w)| {
                json!({
                    "info": info_to_json(&info),
                    "within": w,
                })
            });
            json!({ "result": res })
        }
        Request::PathsByName { path } => {
            json!({ "result": paths_by_name(&path) })
        }
        Request::OpenAuthorized {
            requested,
            roots,
            hidden,
        } => {
            let res = open_authorized(&requested, &roots, hidden)
                .ok()
                .map(|auth| {
                    let out = json!({
                        "file": auth.file,
                        "mime": auth.mime,
                        "size": auth.size,
                    });
                    auth.close();
                    out
                });
            json!({ "result": res })
        }
        Request::ByteRange {
            header,
            if_range,
            size,
        } => {
            let res = match byte_range(header.as_deref(), if_range, size) {
                ByteRange::Whole => json!("whole"),
                ByteRange::Unsatisfiable => json!("unsatisfiable"),
                ByteRange::Range { start, end } => json!([start, end]),
            };
            json!({ "result": res })
        }
        Request::FileHeaders {
            path,
            name,
            size,
            mime,
            kind,
            download,
            page_csp,
        } => {
            let info = FileInfo {
                path,
                name,
                size,
                mime,
                kind: parse_kind(&kind),
                modified: String::new(),
            };
            let h = file_headers(&info, download, page_csp.as_deref());
            let mut hdrs = serde_json::Map::new();
            for (k, v) in h.headers {
                hdrs.insert(k.to_ascii_lowercase(), Value::String(v));
            }
            json!({
                "result": {
                    "type": h.content_type,
                    "headers": hdrs,
                }
            })
        }
        Request::PageMediaSource {
            host,
            secure,
            forwarded_host,
        } => {
            json!({
                "result": page_media_source(host.as_deref(), secure, forwarded_host.as_deref())
            })
        }
        Request::CrossSiteFileRead {
            sec_fetch_site,
            sec_fetch_mode,
        } => {
            json!({
                "result": cross_site_file_read(sec_fetch_site.as_deref(), sec_fetch_mode.as_deref())
            })
        }
        Request::PageWithLocalFiles { path, within } => {
            let mut grants = 0usize;
            let res = page_with_local_files(&path, None, &mut |_| grants += 1, within.as_deref())
                .ok()
                .map(|html| json!({ "html": html, "media_count": grants }));
            json!({ "result": res })
        }
        Request::TextEditAllowed {
            access_kind,
            via,
            role,
            reason,
            bridge,
            proxied,
        } => {
            let access = if access_kind == "full" {
                Access::Full {
                    via: via.unwrap_or_default(),
                    role: role.unwrap_or_default(),
                }
            } else {
                Access::None {
                    reason: reason.unwrap_or_default(),
                }
            };
            json!({ "result": text_edit_allowed(&access, bridge, proxied) })
        }
        Request::ReadEditableText { path, cwd } => match read_editable_text(&path, &cwd) {
            Ok(ed) => {
                json!({
                    "ok": true,
                    "path": ed.path,
                    "text": ed.text,
                    "revision": ed.revision,
                })
            }
            Err(err) => edit_err_to_json(&err),
        },
        Request::SaveEditableText {
            path,
            cwd,
            revision,
            text,
        } => match save_editable_text(&path, &cwd, &revision, &text) {
            Ok(saved) => json!({
                "ok": true,
                "revision": saved.revision,
            }),
            Err(err) => edit_err_to_json(&err),
        },
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req),
            Err(err) => json!({ "error": format!("invalid request: {err}") }),
        };
        serde_json::to_writer(&mut out, &resp).map_err(io::Error::other)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
