use crate::guards::decode_uri_component;
use bytes::Bytes;
use http::{HeaderMap, Method, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Path, PathBuf};

pub type RespBody = BoxBody<Bytes, hyper::Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaticMode {
    Rust,
    Node,
}

impl StaticMode {
    pub fn from_env_str(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("node") => Self::Node,
            _ => Self::Rust,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrecompressedEncoding {
    Br,
    Gzip,
}

impl PrecompressedEncoding {
    fn ext(self) -> &'static str {
        match self {
            Self::Br => ".br",
            Self::Gzip => ".gz",
        }
    }

    fn header_value(self) -> &'static str {
        match self {
            Self::Br => "br",
            Self::Gzip => "gzip",
        }
    }
}

fn is_compressible_ext(ext: &str) -> bool {
    matches!(ext, "html" | "js" | "mjs" | "css" | "svg" | "json" | "webmanifest" | "wasm")
}

fn parse_q_value(params: impl Iterator<Item = impl AsRef<str>>) -> f32 {
    for param in params {
        let p = param.as_ref().trim();
        if let Some((k, v)) = p.split_once('=')
            && k.trim().eq_ignore_ascii_case("q")
        {
            return match v.trim().parse::<f32>() {
                Ok(q) if q.is_finite() && (0.0..=1.0).contains(&q) => q,
                _ => 0.0,
            };
        }
    }
    1.0
}

fn accepted_encodings(headers: &HeaderMap) -> Vec<PrecompressedEncoding> {
    let mut br_q: Option<f32> = None;
    let mut gzip_q: Option<f32> = None;
    let mut star_q: Option<f32> = None;

    for val in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = val.to_str() else { continue };
        for item in raw.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            if coding.is_empty() {
                continue;
            }
            let q = parse_q_value(parts);
            match coding.as_str() {
                "br" => br_q = Some(br_q.map_or(q, |prev| prev.max(q))),
                "gzip" | "x-gzip" => gzip_q = Some(gzip_q.map_or(q, |prev| prev.max(q))),
                "*" => star_q = Some(star_q.map_or(q, |prev| prev.max(q))),
                _ => {}
            }
        }
    }

    let eff_br = br_q.unwrap_or_else(|| star_q.unwrap_or(0.0));
    let eff_gzip = gzip_q.unwrap_or_else(|| star_q.unwrap_or(0.0));
    let mut out = Vec::with_capacity(2);
    if eff_br > 0.0 && eff_gzip > 0.0 {
        if eff_gzip > eff_br {
            out.push(PrecompressedEncoding::Gzip);
            out.push(PrecompressedEncoding::Br);
        } else {
            out.push(PrecompressedEncoding::Br);
            out.push(PrecompressedEncoding::Gzip);
        }
    } else if eff_br > 0.0 {
        out.push(PrecompressedEncoding::Br);
    } else if eff_gzip > 0.0 {
        out.push(PrecompressedEncoding::Gzip);
    }
    out
}

fn try_read_precompressed(
    dist_root: &Path,
    real: &Path,
    orig_meta: &Metadata,
    encodings: &[PrecompressedEncoding],
) -> Option<(Vec<u8>, &'static str)> {
    let orig_mtime = orig_meta.modified().ok()?;
    let orig_len = orig_meta.len();
    for &enc in encodings {
        let mut sidecar = OsString::from(real.as_os_str());
        sidecar.push(enc.ext());
        let Ok(sidecar_real) = std::fs::canonicalize(PathBuf::from(sidecar)) else {
            continue;
        };
        if !sidecar_real.starts_with(dist_root) || sidecar_real == dist_root {
            continue;
        }
        let Ok(sidecar_meta) = std::fs::metadata(&sidecar_real) else {
            continue;
        };
        if !sidecar_meta.is_file() || sidecar_meta.len() >= orig_len {
            continue;
        }
        let Ok(sidecar_mtime) = sidecar_meta.modified() else {
            continue;
        };
        if sidecar_mtime < orig_mtime {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&sidecar_real) {
            return Some((bytes, enc.header_value()));
        }
    }
    None
}

/// Verbatim port of `resolveDefaultWebDistDir` in `initializer/src/server.mjs`.
pub fn resolve_default_web_dist_dir(
    env: &HashMap<String, String>,
    deploy_root: &Path,
) -> Option<PathBuf> {
    if env.get("CODINGHUB_LEGACY_PORTAL").map(String::as_str) == Some("1") {
        return None;
    }
    let raw = env
        .get("CODINGHUB_WEB_DIST_DIR")
        .map(|s| s.trim())
        .unwrap_or("");
    if !raw.is_empty() {
        return validate_web_dist_dir(Path::new(raw));
    }
    if env.get("CODINGHUB_WEB_ONLY").map(String::as_str) == Some("1") {
        return None;
    }
    validate_web_dist_dir(&deploy_root.join("web").join("dist"))
}

fn validate_web_dist_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() || !dir.join("index.html").is_file() {
        return None;
    }
    std::fs::canonicalize(dir).ok()
}

fn mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "json" | "map" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json; charset=utf-8",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn has_traversal(value: &str) -> bool {
    value.contains('\0') || value.contains('\\') || value.split('/').any(|seg| seg == "..")
}

fn plain_response(status: StatusCode, body: &'static str) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from_static(body.as_bytes())).map_err(|e| match e {}).boxed())
        .expect("static plain response")
}

/// Verbatim port of `tryServeWebDistStatic` in `initializer/src/server.mjs`.
/// Returns `Some(resp)` if handled (200/400/403/404), or `None` to fall through.
pub fn try_serve_web_dist_static(
    dist_root: &Path,
    method: &Method,
    headers: &HeaderMap,
    raw_uri: &str,
    pathname: &str,
) -> Option<Response<RespBody>> {
    if *method != Method::GET && *method != Method::HEAD {
        return None;
    }
    if pathname.starts_with("/_")
        || pathname.starts_with("/api/")
        || pathname == "/ws"
        || pathname.starts_with("/ws/")
        || pathname == "/sw.js"
    {
        return None;
    }

    let raw_path = raw_uri.split('?').next().unwrap_or("/");
    let raw_path = if raw_path.is_empty() { "/" } else { raw_path };
    let (Some(decoded_raw), Some(decoded_path)) =
        (decode_uri_component(raw_path), decode_uri_component(pathname))
    else {
        return Some(plain_response(StatusCode::BAD_REQUEST, "Bad Request"));
    };

    if has_traversal(raw_path)
        || has_traversal(&decoded_raw)
        || has_traversal(pathname)
        || has_traversal(&decoded_path)
    {
        return Some(plain_response(StatusCode::FORBIDDEN, "Forbidden"));
    }

    let rel = if decoded_path == "/" {
        "index.html"
    } else {
        let trimmed = decoded_path.trim_start_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        trimmed
    };

    let lower_rel = rel.to_ascii_lowercase();
    if lower_rel.ends_with(".br") || lower_rel.ends_with(".gz") {
        return Some(plain_response(StatusCode::NOT_FOUND, "Not Found"));
    }

    let candidate = dist_root.join(rel);
    if !candidate.exists() {
        return None;
    }
    let Ok(real) = std::fs::canonicalize(&candidate) else {
        return None;
    };
    if !real.starts_with(dist_root) || real == dist_root {
        return Some(plain_response(StatusCode::FORBIDDEN, "Forbidden"));
    }
    let Ok(meta) = std::fs::metadata(&real) else {
        return None;
    };
    if !meta.is_file() {
        return None;
    }

    let ext = real
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let compressible = is_compressible_ext(&ext);
    let (bytes, encoding) = if compressible {
        let encodings = accepted_encodings(headers);
        if let Some((enc_bytes, enc_hdr)) = try_read_precompressed(dist_root, &real, &meta, &encodings) {
            (enc_bytes, Some(enc_hdr))
        } else {
            let Ok(raw_bytes) = std::fs::read(&real) else {
                return None;
            };
            (raw_bytes, None)
        }
    } else {
        let Ok(raw_bytes) = std::fs::read(&real) else {
            return None;
        };
        (raw_bytes, None)
    };

    let content_type = mime_for_ext(&ext);
    let cache_control = if ext == "html" {
        "no-cache"
    } else if decoded_path.starts_with("/assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };

    let len = bytes.len();
    let body = if *method == Method::HEAD {
        Full::new(Bytes::new()).map_err(|e| match e {}).boxed()
    } else {
        Full::new(Bytes::from(bytes)).map_err(|e| match e {}).boxed()
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::CONTENT_LENGTH, len.to_string());
    if compressible {
        builder = builder.header(header::VARY, "Accept-Encoding");
    }
    if let Some(enc) = encoding {
        builder = builder.header(header::CONTENT_ENCODING, enc);
    }
    Some(builder.body(body).expect("static 200 response"))
}
