//! Embedded standalone executable payload and server.
//!
//! `ferrite build --standalone` can append a compressed asset/renderer payload
//! to a copy of the Ferrite executable. At startup the executable detects that
//! footer and serves the application directly, without Cargo or SDK sources.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use ferrite_core::{FerriteError, Result};

const MAGIC: &[u8; 16] = b"FERRITE_PAYLOAD1";
const FOOTER_LEN: usize = 8 + 8 + 16;
const FORMAT_VERSION: u32 = 1;
const MAX_PAYLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// SSR execution data embedded in a standalone executable.
#[derive(Debug, Clone)]
pub struct EmbeddedSsr {
    /// Serialized [`crate::SsrRendererArtifact`].
    pub artifact: Vec<u8>,
    /// Runtime selection/limits.
    pub runtime: ferrite_config::RuntimeConfig,
    /// SSR route selection.
    pub routes: ferrite_config::SsrConfig,
}

/// Complete application payload embedded after the executable image.
#[derive(Debug, Clone)]
pub struct EmbeddedPayload {
    /// Web-path (`/assets/app.js`) to bytes.
    pub assets: BTreeMap<String, Vec<u8>>,
    /// SSR renderer and configuration, when this is an SSR application.
    pub ssr: Option<EmbeddedSsr>,
    /// URL base path served by this payload.
    pub base: String,
}

fn write_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    write_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn write_text(out: &mut Vec<u8>, text: &str) {
    write_u32(out, text.len() as u32);
    out.extend_from_slice(text.as_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    fn take_exact(&mut self, count: usize) -> Result<&'a [u8]> {
        if self.bytes.len().saturating_sub(self.offset) < count {
            return Err(FerriteError::Build(
                "embedded standalone payload is truncated".into(),
            ));
        }
        let start = self.offset;
        self.offset += count;
        Ok(&self.bytes[start..self.offset])
    }

    fn u32(&mut self) -> Result<u32> {
        let bytes = self.take_exact(4)?;
        Ok(u32::from_le_bytes(bytes.try_into().expect("u32 length")))
    }

    fn u64(&mut self) -> Result<u64> {
        let bytes = self.take_exact(8)?;
        Ok(u64::from_le_bytes(bytes.try_into().expect("u64 length")))
    }

    fn bytes(&mut self) -> Result<Vec<u8>> {
        let len = self.u64()?;
        if len > MAX_PAYLOAD_BYTES {
            return Err(FerriteError::Build(
                "embedded standalone payload section is too large".into(),
            ));
        }
        Ok(self.take_exact(len as usize)?.to_vec())
    }

    fn text(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        let bytes = self.take_exact(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|error| {
            FerriteError::Build(format!(
                "embedded standalone payload text is not UTF-8: {error}"
            ))
        })
    }

    fn finish(self) -> Result<()> {
        if self.offset == self.bytes.len() {
            Ok(())
        } else {
            Err(FerriteError::Build(
                "embedded standalone payload has trailing bytes".into(),
            ))
        }
    }
}

/// Serialize and gzip a payload.
pub fn encode_payload(payload: &EmbeddedPayload) -> Result<Vec<u8>> {
    Ok(encode_payload_parts(payload)?.0)
}

fn encode_payload_parts(payload: &EmbeddedPayload) -> Result<(Vec<u8>, u64)> {
    let mut raw = Vec::new();
    write_u32(&mut raw, FORMAT_VERSION);
    write_u32(&mut raw, payload.assets.len() as u32);
    for (path, bytes) in &payload.assets {
        if !path.starts_with('/') || path.contains('\0') {
            return Err(FerriteError::Build(format!(
                "embedded asset path must be rooted and NUL-free: {path:?}"
            )));
        }
        write_text(&mut raw, path);
        write_bytes(&mut raw, bytes);
    }
    write_text(&mut raw, &payload.base);
    if let Some(ssr) = &payload.ssr {
        raw.push(1);
        write_bytes(&mut raw, &ssr.artifact);
        write_text(
            &mut raw,
            &serde_json::to_string(&ssr.runtime).map_err(FerriteError::Json)?,
        );
        write_text(
            &mut raw,
            &serde_json::to_string(&ssr.routes).map_err(FerriteError::Json)?,
        );
    } else {
        raw.push(0);
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&raw).expect("gzip write");
    let raw_len = raw.len() as u64;
    Ok((encoder.finish().expect("gzip finish"), raw_len))
}

fn decode_raw(raw: &[u8]) -> Result<EmbeddedPayload> {
    let mut reader = Reader {
        bytes: raw,
        offset: 0,
    };
    if reader.u32()? != FORMAT_VERSION {
        return Err(FerriteError::Build(
            "unsupported embedded standalone payload version".into(),
        ));
    }
    let count = reader.u32()? as usize;
    let mut assets = BTreeMap::new();
    for _ in 0..count {
        let path = reader.text()?;
        let bytes = reader.bytes()?;
        if assets.insert(path.clone(), bytes).is_some() {
            return Err(FerriteError::Build(format!(
                "embedded standalone payload duplicates asset {path:?}"
            )));
        }
    }
    let base = reader.text()?;
    let has_ssr = match reader.take_exact(1)?[0] {
        0 => false,
        1 => true,
        flag => {
            return Err(FerriteError::Build(format!(
                "invalid embedded standalone SSR flag {flag}"
            )))
        }
    };
    let ssr = if has_ssr {
        let artifact = reader.bytes()?;
        let runtime = serde_json::from_str(&reader.text()?).map_err(FerriteError::Json)?;
        let routes = serde_json::from_str(&reader.text()?).map_err(FerriteError::Json)?;
        Some(EmbeddedSsr {
            artifact,
            runtime,
            routes,
        })
    } else {
        None
    };
    reader.finish()?;
    Ok(EmbeddedPayload { assets, ssr, base })
}

/// Decode a gzipped payload image (without the executable footer).
pub fn decode_payload_image(compressed: &[u8], uncompressed_len: u64) -> Result<EmbeddedPayload> {
    if uncompressed_len > MAX_PAYLOAD_BYTES {
        return Err(FerriteError::Build(format!(
            "embedded standalone payload exceeds {} bytes",
            MAX_PAYLOAD_BYTES
        )));
    }
    let mut decoder = flate2::read::GzDecoder::new(compressed);
    let mut raw = Vec::with_capacity(uncompressed_len as usize);
    decoder.read_to_end(&mut raw).map_err(|error| {
        FerriteError::Build(format!(
            "cannot decompress embedded standalone payload: {error}"
        ))
    })?;
    if raw.len() as u64 != uncompressed_len {
        return Err(FerriteError::Build(
            "embedded standalone payload length does not match its footer".into(),
        ));
    }
    decode_raw(&raw)
}

fn footer(bytes: &[u8]) -> Option<(usize, u64)> {
    if bytes.len() < FOOTER_LEN || &bytes[bytes.len() - 16..] != MAGIC {
        return None;
    }
    let footer = &bytes[bytes.len() - FOOTER_LEN..];
    let compressed_len = u64::from_le_bytes(footer[..8].try_into().expect("u64 length"));
    let uncompressed_len = u64::from_le_bytes(footer[8..16].try_into().expect("u64 length"));
    let compressed_len = usize::try_from(compressed_len).ok()?;
    if compressed_len > bytes.len().saturating_sub(FOOTER_LEN) {
        return None;
    }
    Some((compressed_len, uncompressed_len))
}

/// Length of the executable image before any embedded payload.
#[must_use]
pub fn executable_image_len(bytes: &[u8]) -> usize {
    if let Some((compressed_len, _)) = footer(bytes) {
        bytes.len() - FOOTER_LEN - compressed_len
    } else {
        bytes.len()
    }
}

/// Decode the payload embedded in executable bytes, when present.
pub fn decode_executable_payload(bytes: &[u8]) -> Result<Option<EmbeddedPayload>> {
    let Some((compressed_len, uncompressed_len)) = footer(bytes) else {
        return Ok(None);
    };
    let start = bytes.len() - FOOTER_LEN - compressed_len;
    decode_payload_image(&bytes[start..start + compressed_len], uncompressed_len).map(Some)
}

/// Append a payload and footer to an executable image.
pub fn append_payload_image(mut executable: Vec<u8>, payload: &EmbeddedPayload) -> Result<Vec<u8>> {
    executable.truncate(executable_image_len(&executable));
    let (compressed, raw_len) = encode_payload_parts(payload)?;
    executable.extend_from_slice(&compressed);
    executable.extend_from_slice(&(compressed.len() as u64).to_le_bytes());
    executable.extend_from_slice(&raw_len.to_le_bytes());
    executable.extend_from_slice(MAGIC);
    Ok(executable)
}

/// Load the payload embedded in the current executable, when any.
pub fn load_current_payload() -> Result<Option<EmbeddedPayload>> {
    let exe = std::env::current_exe()?;
    let mut file = std::fs::File::open(&exe).map_err(|error| {
        FerriteError::Build(format!(
            "cannot open current executable {} for embedded standalone payload: {error}",
            exe.display()
        ))
    })?;
    let executable_len = file.metadata()?.len();
    if executable_len < FOOTER_LEN as u64 {
        return Ok(None);
    }
    file.seek(std::io::SeekFrom::End(-(FOOTER_LEN as i64)))?;
    let mut footer = [0_u8; FOOTER_LEN];
    file.read_exact(&mut footer)?;
    if &footer[16..] != MAGIC {
        return Ok(None);
    }
    let compressed_len = u64::from_le_bytes(footer[..8].try_into().expect("u64 length"));
    let uncompressed_len = u64::from_le_bytes(footer[8..16].try_into().expect("u64 length"));
    let payload_len = compressed_len
        .checked_add(FOOTER_LEN as u64)
        .ok_or_else(|| FerriteError::Build("embedded standalone payload length overflow".into()))?;
    if payload_len > executable_len {
        return Err(FerriteError::Build(
            "embedded standalone payload extends before the executable".into(),
        ));
    }
    let compressed_len = usize::try_from(compressed_len).map_err(|_| {
        FerriteError::Build("embedded standalone payload does not fit in memory".into())
    })?;
    file.seek(std::io::SeekFrom::Start(executable_len - payload_len))?;
    let mut compressed = vec![0_u8; compressed_len];
    file.read_exact(&mut compressed)?;
    decode_payload_image(&compressed, uncompressed_len).map(Some)
}

#[derive(Clone)]
struct EmbeddedState {
    assets: Arc<BTreeMap<String, bytes::Bytes>>,
    renderer: Option<Arc<dyn ferrite_ssr::SsrAdapter>>,
    base: String,
    routes: ferrite_config::SsrConfig,
}

fn asset_lookup(
    assets: &BTreeMap<String, bytes::Bytes>,
    relative: &str,
) -> Option<(&'static str, bytes::Bytes)> {
    let direct = format!("/{}", relative.trim_start_matches('/'));
    let mut candidates = vec![direct.clone()];
    if direct.ends_with('/') {
        candidates.push(format!("{direct}index.html"));
    } else if !direct.rsplit('/').next().unwrap_or_default().contains('.') {
        candidates.push(format!("{direct}/index.html"));
    }
    for candidate in candidates {
        if let Some(bytes) = assets.get(&candidate) {
            return Some((crate::package::content_type_for(&candidate), bytes.clone()));
        }
    }
    None
}

fn asset_response(
    assets: &BTreeMap<String, bytes::Bytes>,
    relative: &str,
    head: bool,
) -> axum::response::Response {
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse as _;
    match asset_lookup(assets, relative) {
        Some((mime, bytes)) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                mime.parse().expect("valid embedded MIME"),
            );
            headers.insert(
                axum::http::header::CONTENT_LENGTH,
                bytes
                    .len()
                    .to_string()
                    .parse()
                    .expect("valid embedded asset length"),
            );
            let body = if head {
                axum::body::Body::empty()
            } else {
                axum::body::Body::from(bytes)
            };
            (headers, body).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn normalize_base(base: &str) -> String {
    if base == "/" {
        "/".to_string()
    } else {
        format!("{}/", base.trim_end_matches('/'))
    }
}

fn build_state(payload: EmbeddedPayload) -> Result<EmbeddedState> {
    let base = normalize_base(&payload.base);
    let ssr = payload.ssr;
    let assets: BTreeMap<String, bytes::Bytes> = payload
        .assets
        .into_iter()
        .map(|(path, bytes)| (path, bytes::Bytes::from(bytes)))
        .collect();
    let mut renderer = None;
    let mut routes = ferrite_config::SsrConfig::default();
    if let Some(ssr) = ssr {
        if ssr.runtime.backend != "rquickjs" {
            return Err(FerriteError::Build(
                "embedded standalone renderer requires runtime.backend = rquickjs".into(),
            ));
        }
        routes = ssr.routes;
        let artifact = crate::SsrRendererArtifact::from_bytes(&ssr.artifact)?;
        let shell = if artifact.requires_default_shell() {
            let (_, shell) = asset_lookup(&assets, "index.html").ok_or_else(|| {
                FerriteError::Build(
                    "embedded standalone payload lacks the default SSR shell".into(),
                )
            })?;
            String::from_utf8(shell.to_vec()).map_err(|error| {
                FerriteError::Build(format!("embedded SSR shell is not UTF-8: {error}"))
            })?
        } else {
            String::new()
        };
        #[cfg(feature = "rquickjs")]
        {
            let engine: Arc<dyn ferrite_runtime::JsRuntime> =
                Arc::new(ferrite_runtime::quickjs::QuickJsRuntime::new(
                    ferrite_runtime::quickjs::QuickJsOptions {
                        request_timeout_ms: ssr.runtime.request_timeout_ms,
                        queue_capacity: ssr.runtime.queue_capacity,
                        max_request_bytes: ssr.runtime.max_request_bytes,
                    },
                ));
            renderer =
                Some(artifact.into_streaming_adapter(engine, shell, &base, routes.streaming)?);
        }
        #[cfg(not(feature = "rquickjs"))]
        {
            return Err(FerriteError::Build(
                "this Ferrite executable was built without the rquickjs feature".into(),
            ));
        }
    }
    Ok(EmbeddedState {
        assets: Arc::new(assets),
        renderer,
        base,
        routes,
    })
}

async fn embedded_handler(
    axum::extract::State(state): axum::extract::State<EmbeddedState>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::http::{Method, StatusCode};
    use axum::response::IntoResponse as _;

    let path = uri.path();
    if state.base != "/" && (path == "/" || path == state.base.trim_end_matches('/')) {
        let location = match uri.query() {
            Some(query) => format!("{}?{query}", state.base),
            None => state.base.clone(),
        };
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(axum::http::header::LOCATION, location)],
        )
            .into_response();
    }
    let Some(relative) = path.strip_prefix(&state.base) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if state.renderer.is_some() && (relative == "server" || relative.starts_with("server/")) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if state.renderer.is_some() && state.routes.matches_route(&format!("/{relative}")) {
        let request_headers: Vec<_> = headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), value.to_string()))
            })
            .collect();
        let request = ferrite_ssr::SsrHttpRequest {
            method: method.to_string(),
            uri: uri.to_string(),
            headers: request_headers.clone(),
            body: body.to_vec(),
        };
        let context = ferrite_ssr::SsrContext {
            url: uri.to_string(),
            headers: request_headers.into_iter().collect(),
            ..Default::default()
        };
        let renderer = state.renderer.as_ref().expect("renderer checked");
        return match renderer.render(request, context).await {
            Ok(response) => ferrite_server::ssr_http_response(response, method == Method::HEAD),
            Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
        };
    }
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(axum::http::header::ALLOW, "GET, HEAD")],
        )
            .into_response();
    }
    asset_response(&state.assets, relative, method == Method::HEAD)
}

/// Serve an embedded payload until process termination.
pub async fn serve_embedded_payload(payload: EmbeddedPayload) -> Result<()> {
    let state = build_state(payload)?;
    let app = axum::Router::new()
        .fallback(embedded_handler)
        .with_state(state);
    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let port = std::env::var("PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(8080);
    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}"))
        .await
        .map_err(|error| {
            FerriteError::Other(format!("cannot bind embedded standalone server: {error}"))
        })?;
    println!("listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .await
        .map_err(|error| FerriteError::Other(format!("embedded standalone server failed: {error}")))
}

/// If the current executable carries a payload, serve it and return `Some`.
pub async fn serve_current_embedded() -> Result<Option<()>> {
    let Some(payload) = load_current_payload()? else {
        return Ok(None);
    };
    serve_embedded_payload(payload).await.map(Some)
}

/// Write `bytes` as an executable payload binary using the source permissions.
pub fn write_executable_payload(
    template: &Path,
    destination: &Path,
    payload: &EmbeddedPayload,
) -> Result<()> {
    let metadata = std::fs::symlink_metadata(template)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(FerriteError::Build(
            "standalone runtime template must be an ordinary executable file".into(),
        ));
    }
    let template_bytes = std::fs::read(template).map_err(|error| {
        FerriteError::Build(format!(
            "cannot read standalone runtime template {}: {error}",
            template.display()
        ))
    })?;
    let bytes = append_payload_image(template_bytes, payload)?;
    let _publication = crate::ssg::PublicationLock::acquire(destination)?;
    if std::fs::symlink_metadata(destination)
        .is_ok_and(|metadata| metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err(FerriteError::Build(
            "standalone binary destination must be an ordinary file".into(),
        ));
    }
    let staged = tempfile::NamedTempFile::new_in(destination.parent().ok_or_else(|| {
        FerriteError::Build("standalone binary destination has no parent".into())
    })?)?;
    std::fs::write(staged.path(), &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = metadata.permissions().mode();
        std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(mode))?;
    }
    staged.as_file().sync_all()?;
    staged.persist(destination).map_err(|error| {
        FerriteError::Build(format!(
            "cannot publish embedded standalone binary {}: {error}",
            destination.display()
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> EmbeddedPayload {
        EmbeddedPayload {
            assets: BTreeMap::from([
                ("/index.html".to_string(), b"<h1>embedded</h1>".to_vec()),
                ("/assets/app.js".to_string(), b"console.log(1)".to_vec()),
            ]),
            ssr: None,
            base: "/".into(),
        }
    }

    #[test]
    fn payload_roundtrips_through_executable_footer() {
        let executable = b"pretend executable bytes".to_vec();
        let appended = append_payload_image(executable.clone(), &payload()).unwrap();
        assert!(appended.len() > executable.len());
        assert!(decode_executable_payload(&executable).unwrap().is_none());
        let decoded = decode_executable_payload(&appended).unwrap().unwrap();
        assert_eq!(decoded.assets.len(), 2);
        assert_eq!(decoded.assets["/index.html"], b"<h1>embedded</h1>");
        assert!(decoded.ssr.is_none());
    }

    #[test]
    fn appending_replaces_an_existing_payload() {
        let first = append_payload_image(b"executable".to_vec(), &payload()).unwrap();
        let mut second_payload = payload();
        second_payload
            .assets
            .insert("/new.txt".into(), b"new".to_vec());
        let second = append_payload_image(first, &second_payload).unwrap();
        let decoded = decode_executable_payload(&second).unwrap().unwrap();
        assert_eq!(decoded.assets.len(), 3);
        assert!(decoded.assets.contains_key("/new.txt"));
    }

    #[tokio::test]
    async fn static_server_public_assets_are_served() {
        let mut assets = BTreeMap::new();
        assets.insert(
            "/server/public.txt".to_string(),
            bytes::Bytes::from_static(b"public"),
        );
        let state = EmbeddedState {
            assets: Arc::new(assets),
            renderer: None,
            base: "/".into(),
            routes: ferrite_config::SsrConfig::default(),
        };
        let response = embedded_handler(
            axum::extract::State(state),
            axum::http::Method::GET,
            "/server/public.txt".parse().unwrap(),
            axum::http::HeaderMap::new(),
            axum::body::Bytes::new(),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"public");
    }

    #[test]
    fn asset_lookup_finds_nested_index() {
        let mut assets = BTreeMap::new();
        assets.insert(
            "/products/item/index.html".to_string(),
            bytes::Bytes::from_static(b"nested"),
        );
        assert_eq!(
            asset_lookup(&assets, "products/item").map(|(_, bytes)| bytes),
            Some(bytes::Bytes::from_static(b"nested"))
        );
    }
}
