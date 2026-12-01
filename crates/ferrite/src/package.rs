//! Single-binary packaging + cross-target builds (spec §51–§54).
//!
//! `ferrite build --standalone` writes a self-contained Rust server scaffold
//! next to `dist/`. With `embed_assets` (default) every output file is baked
//! into the binary via `include_bytes!` (optionally gzipped), so the result
//! is one file that serves the app with no sibling `dist/`. With `--target
//! <triple>` the scaffold is compiled in place (`cargo build --release
//! --target`), with loud errors when the toolchain or target is missing.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use ferrite_core::{FerriteError, Result};

/// Scaffold directory name inside the output dir.
pub const SCAFFOLD_DIR: &str = "standalone";
/// Scaffold binary name.
pub const APP_NAME: &str = "ferrite-app";

/// Standalone packaging options (from [`ferrite_config::PackageConfig`]).
#[derive(Debug, Clone)]
pub struct StandaloneOptions {
    /// Bake output files into the binary (default true).
    pub embed_assets: bool,
    /// Gzip embedded files (default true; adds a `flate2` scaffold dep).
    pub compress_assets: bool,
    /// Cross-compilation triple (`cargo build --target`), when set.
    pub target: Option<String>,
    /// Explicit `cargo` binary (caller-owned; `None` = resolve from `PATH`).
    pub cargo: Option<PathBuf>,
}

/// What [`write_standalone`] produced.
#[derive(Debug, Clone)]
pub struct StandaloneReport {
    /// Scaffold directory.
    pub dir: PathBuf,
    /// Embedded/served files.
    pub files: usize,
    /// Raw output bytes covered.
    pub bytes: u64,
    /// Bytes that land in the binary (post-gzip when compressed).
    pub embedded_bytes: u64,
    /// Built binary (copied next to the output dir), when `--target` built.
    pub binary: Option<PathBuf>,
}

pub(crate) fn unsupported_ssr_standalone() -> FerriteError {
    FerriteError::Build("SSR standalone packaging is unavailable: the current scaffold serves static files and cannot execute a renderer. Build without --standalone and use ferrite preview with the explicitly selected rquickjs runtime; standalone SSR renderer packaging must be implemented before this profile can be advertised".into())
}

/// MIME type for a web path (generated server + tests share this).
#[must_use]
pub fn content_type_for(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "txt" | "md" => "text/plain; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

/// Walk `out_dir` into web-path → disk-path pairs, skipping the scaffold
/// itself. Web paths are `/`-rooted with `/` separators, sorted.
pub fn collect_assets(out_dir: &Path) -> Result<BTreeMap<String, PathBuf>> {
    if std::fs::symlink_metadata(out_dir)?.file_type().is_symlink() {
        return Err(FerriteError::Build(format!(
            "standalone output directory must not be a symlink: {}",
            out_dir.display()
        )));
    }
    let mut files = BTreeMap::new();
    let private_server = out_dir.join("server");
    let has_server = private_server.join("manifest.json").is_file()
        || private_server
            .join(crate::SsrRendererArtifact::FILE_NAME)
            .is_file();
    let mut stack = vec![out_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|error| {
            FerriteError::Build(format!("cannot read {}: {error}", dir.display()))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                FerriteError::Build(format!("cannot read {}: {error}", dir.display()))
            })?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(FerriteError::Build(format!("standalone assets must not contain symlinks: {}; copy the intended asset into the output directory", path.display())));
            }
            if kind.is_dir() {
                if has_server && path == private_server {
                    continue;
                }
                if path.parent() == Some(out_dir)
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            name == SCAFFOLD_DIR || name.starts_with(".ferrite-scaffold-")
                        })
                {
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() {
                let rel = path.strip_prefix(out_dir).map_err(|error| {
                    FerriteError::Build(format!("cannot relativize {}: {error}", path.display()))
                })?;
                let mut web = String::from("/");
                web.push_str(&rel.to_string_lossy().replace('\\', "/"));
                files.insert(web, path);
            }
        }
    }
    Ok(files)
}

fn embedded_binary_name() -> String {
    format!("{APP_NAME}{}", std::env::consts::EXE_SUFFIX)
}

fn standalone_runtime_template() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("FERRITE_STANDALONE_TEMPLATE") {
        return Ok(PathBuf::from(path));
    }
    let current = std::env::current_exe().map_err(|error| {
        FerriteError::Build(format!(
            "cannot locate the current Ferrite executable for standalone packaging: {error}"
        ))
    })?;
    Ok(current)
}

fn standalone_binary_dir(out_dir: &Path) -> PathBuf {
    let output_name = out_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("dist");
    out_dir
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(format!("{output_name}-standalone"))
}

fn prepare_standalone_binary_dir(out_dir: &Path) -> Result<PathBuf> {
    let dir = standalone_binary_dir(out_dir);
    if std::fs::symlink_metadata(&dir).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(FerriteError::Build(format!(
            "standalone binary directory must not be a symlink: {}",
            dir.display()
        )));
    }
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn embedded_binary_path(out_dir: &Path) -> PathBuf {
    standalone_binary_dir(out_dir).join(embedded_binary_name())
}

fn write_embedded_binary(
    out_dir: &Path,
    base: &str,
    ssr: Option<crate::standalone_payload::EmbeddedSsr>,
) -> Result<(PathBuf, usize, u64)> {
    let assets = collect_assets(out_dir)?;
    let mut embedded_assets = BTreeMap::new();
    let mut bytes = 0_u64;
    for (web, path) in assets {
        let data = std::fs::read(&path).map_err(|error| {
            FerriteError::Build(format!(
                "cannot read standalone asset {}: {error}",
                path.display()
            ))
        })?;
        bytes += data.len() as u64;
        embedded_assets.insert(web, data);
    }
    if let Some(ssr) = &ssr {
        bytes += ssr.artifact.len() as u64;
    }
    let files = embedded_assets.len() + usize::from(ssr.is_some());
    prepare_standalone_binary_dir(out_dir)?;
    let destination = embedded_binary_path(out_dir);
    crate::standalone_payload::write_executable_payload(
        &standalone_runtime_template()?,
        &destination,
        &crate::standalone_payload::EmbeddedPayload {
            assets: embedded_assets,
            ssr,
            base: base.to_string(),
        },
    )?;
    Ok((destination, files, bytes))
}

/// Gzip `bytes` (deterministic: mtime 0).
fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).expect("gzip write");
    encoder.finish().expect("gzip finish")
}

/// Render `src/assets.rs`: one `include_bytes!` per file plus a lookup.
///
/// `entries` is `(web path, include path relative to src/, gzipped)`.
#[must_use]
pub fn render_assets_rs(entries: &[(String, String, bool)], compress: bool) -> String {
    let mut out = String::from(
        "//! Generated by `ferrite build --standalone`: embedded output files.\n\
         //! Do not edit; regenerate with a fresh build.\n\
         \n\
         /// One embedded file.\n\
         pub struct File {\n\
         /// Web path (`/assets/main-abc.js`).\n\
         pub path: &'static str,\n\
         /// MIME type.\n\
         pub mime: &'static str,\n\
         /// File bytes (gzipped when `gzipped`).\n\
         pub bytes: &'static [u8],\n\
         /// True when `bytes` need gunzipping.\n\
         pub gzipped: bool,\n\
         }\n\
         \n\
         /// Embedded files.\n\
         pub const FILES: &[File] = &[\n",
    );
    for (web, include, gzipped) in entries {
        out.push_str(&format!(
            "    File {{ path: {web:?}, mime: {:?}, bytes: include_bytes!({include:?}), gzipped: {gzipped} }},\n",
            content_type_for(web),
        ));
    }
    out.push_str("];\n\n/// Look up a web path.\n#[must_use]\n");
    if compress {
        out.push_str(
            "pub fn get(path: &str) -> Option<(&'static str, Vec<u8>)> {\n\
             let file = FILES.iter().find(|file| file.path == path)?;\n\
             if file.gzipped {\n\
             let mut decoder = flate2::read::GzDecoder::new(file.bytes);\n\
             let mut out = Vec::new();\n\
             std::io::Read::read_to_end(&mut decoder, &mut out).ok()?;\n\
             Some((file.mime, out))\n\
             } else {\n\
             Some((file.mime, file.bytes.to_vec()))\n\
             }\n\
             }\n",
        );
    } else {
        out.push_str(
            "pub fn get(path: &str) -> Option<(&'static str, Vec<u8>)> {\n\
             let file = FILES.iter().find(|file| file.path == path)?;\n\
             Some((file.mime, file.bytes.to_vec()))\n\
             }\n",
        );
    }
    out
}

/// Render the scaffold server: embedded static lookup, or a
/// sibling-`dist/` static server when not embedding.
fn render_main_rs(embed: bool) -> String {
    if embed {
        String::from(
            "//! Generated by `ferrite build --standalone`.\n\
             //! Serves files embedded in this binary. `PORT`/`HOST` configure binding.\n\
             \n\
             mod assets;\n\
             \n\
             use axum::http::{Method, StatusCode, Uri};\n\
             use axum::response::{IntoResponse, Response};\n\
             \n\
             #[tokio::main]\n\
             async fn main() {\n\
             let host = std::env::var(\"HOST\").unwrap_or_else(|_| \"0.0.0.0\".to_string());\n\
             let port: u16 = std::env::var(\"PORT\")\n\
             .ok()\n\
             .and_then(|port| port.parse().ok())\n\
             .unwrap_or(8080);\n\
             let app = axum::Router::new().fallback(handler);\n\
             let listener = tokio::net::TcpListener::bind(format!(\"{host}:{port}\"))\n\
             .await\n\
             .unwrap();\n\
             println!(\"listening on http://{host}:{port}\");\n\
             axum::serve(listener, app).await.unwrap();\n\
             }\n\
             \n\
             async fn handler(method: Method, uri: Uri) -> Response {\n\
             if method != Method::GET && method != Method::HEAD {\n\
             return (StatusCode::METHOD_NOT_ALLOWED, [(axum::http::header::ALLOW, \"GET, HEAD\")]).into_response();\n\
             }\n\
             let mut path = uri.path().to_string();\n\
             if path.ends_with('/') {\n\
             path.push_str(\"index.html\");\n\
             }\n\
             if let Some(found) = assets::get(&path) {\n\
             return respond(found, method == Method::HEAD);\n\
             }\n\
             StatusCode::NOT_FOUND.into_response()\n\
             }\n\
             \n\
             fn respond((mime, bytes): (&str, Vec<u8>), head: bool) -> Response {\n\
             let mut headers = axum::http::HeaderMap::new();\n\
             headers.insert(\n\
             axum::http::header::CONTENT_TYPE,\n\
             mime.parse().expect(\"valid mime\"),\n\
             );\n\
             headers.insert(axum::http::header::CONTENT_LENGTH, bytes.len().to_string().parse().expect(\"valid asset size\"));\n\
             (headers, if head { Vec::new() } else { bytes }).into_response()\n\
             }\n",
        )
    } else {
        String::from(
            "//! Generated by `ferrite build --standalone`.\n\
             //! Serves the sibling `dist/` output. `PORT`/`HOST` configure binding.\n\
             \n\
             #[tokio::main]\n\
             async fn main() {\n\
             let host = std::env::var(\"HOST\").unwrap_or_else(|_| \"0.0.0.0\".to_string());\n\
             let port: u16 = std::env::var(\"PORT\")\n\
             .ok()\n\
             .and_then(|port| port.parse().ok())\n\
             .unwrap_or(8080);\n\
             let app = axum::Router::new().fallback(tower_http::services::ServeDir::new(\"..\")\n\
             .append_index_html_on_directories(true));\n\
             let listener = tokio::net::TcpListener::bind(format!(\"{host}:{port}\"))\n\
             .await\n\
             .unwrap();\n\
             println!(\"listening on http://{host}:{port}\");\n\
             axum::serve(listener, app).await.unwrap();\n\
             }\n",
        )
    }
}

fn render_cargo_toml(embed: bool, compress: bool) -> String {
    let mut out = String::from(
        "[package]\nname = \"ferrite-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\n\
         axum = { version = \"0.8\", features = [\"ws\"] }\n\
         tokio = { version = \"1\", features = [\"full\"] }\n",
    );
    if compress {
        out.push_str("flate2 = \"1\"\n");
    }
    if !embed {
        out.push_str("tower-http = { version = \"0.6\", features = [\"fs\"] }\n");
    }
    out
}

/// Reject malformed target triples before invoking cargo.
fn validate_triple(target: &str) -> Result<()> {
    let ok = !target.is_empty()
        && target.len() <= 128
        && target.contains('-')
        && !target.contains('/')
        && !target.contains('\\')
        && !target.contains('.')
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(FerriteError::Build(format!(
            "invalid target triple `{target}` (expected e.g. `x86_64-unknown-linux-musl`)"
        )))
    }
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|path| {
                path.is_file()
                    && path
                        .metadata()
                        .map(|meta| {
                            std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111
                                != 0
                        })
                        .unwrap_or(false)
            })
    })
}

/// True when the target's std is installed. Prefers `rustup`; without it,
/// accepts any triple `rustc` knows and lets cargo fail loudly otherwise.
fn target_installed(target: &str) -> Result<bool> {
    if let Some(rustup) = find_on_path("rustup") {
        let output = Command::new(rustup)
            .args(["target", "list", "--installed"])
            .output()
            .map_err(|error| FerriteError::Build(format!("cannot run rustup: {error}")))?;
        let list = String::from_utf8_lossy(&output.stdout);
        return Ok(list.lines().any(|line| line.trim() == target));
    }
    let Some(rustc) = find_on_path("rustc") else {
        return Err(FerriteError::Build(
            "cannot check target: neither `rustup` nor `rustc` is on PATH".to_string(),
        ));
    };
    let output = Command::new(rustc)
        .args(["--print", "target-list"])
        .output()
        .map_err(|error| FerriteError::Build(format!("cannot run rustc: {error}")))?;
    let list = String::from_utf8_lossy(&output.stdout);
    Ok(list.lines().any(|line| line.trim() == target))
}

/// Compile the scaffold for `target`; return the built binary path.
fn cargo_build(dir: &Path, target: &str, cargo: Option<&Path>) -> Result<PathBuf> {
    validate_triple(target)?;
    if !target_installed(target)? {
        return Err(FerriteError::Build(format!(
            "target `{target}` is not installed (run `rustup target add {target}`)"
        )));
    }
    let cargo = match cargo {
        Some(path) => path.to_path_buf(),
        None => find_on_path("cargo").ok_or_else(|| {
            FerriteError::Build("cannot cross-compile: `cargo` is not on PATH".to_string())
        })?,
    };
    let output = Command::new(&cargo)
        .arg("build")
        .arg("--release")
        .arg("--target")
        .arg(target)
        .current_dir(dir)
        .output()
        .map_err(|error| FerriteError::Build(format!("cannot run {}: {error}", cargo.display())))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(15).collect();
        return Err(FerriteError::Build(format!(
            "scaffold build for `{target}` failed:\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        )));
    }
    let exe = if target.contains("windows") {
        format!("{APP_NAME}.exe")
    } else {
        APP_NAME.to_string()
    };
    let binary = dir.join("target").join(target).join("release").join(exe);
    if !binary.is_file() {
        return Err(FerriteError::Build(format!(
            "cargo reported success but {} is missing",
            binary.display()
        )));
    }
    Ok(binary)
}

fn normalize_standalone_base(base: &str) -> Result<String> {
    if base.is_empty() || matches!(base, "." | "./") {
        return Ok("/".into());
    }
    if !base.starts_with('/')
        || base.contains(['?', '#'])
        || base.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(FerriteError::Build(
            "standalone base must be an absolute URL path without traversal/query/fragment".into(),
        ));
    }
    Ok(base.to_string())
}

/// Write the standalone scaffold into `out_dir`, embedding output files and
/// optionally cross-compiling for `opts.target` (§51–§54).
pub fn write_standalone(out_dir: &Path, opts: &StandaloneOptions) -> Result<StandaloneReport> {
    write_standalone_with_base(out_dir, opts, "/")
}

/// Write static standalone output serving the configured URL base.
pub fn write_standalone_with_base(
    out_dir: &Path,
    opts: &StandaloneOptions,
    base: &str,
) -> Result<StandaloneReport> {
    let base = normalize_standalone_base(base)?;
    if out_dir.join("server/manifest.json").is_file()
        || out_dir
            .join("server")
            .join(crate::SsrRendererArtifact::FILE_NAME)
            .is_file()
    {
        return Err(unsupported_ssr_standalone());
    }
    let mut report = write_standalone_scaffold(out_dir, opts, None)?;
    if opts.embed_assets {
        let (binary, _, _) = write_embedded_binary(out_dir, &base, None)?;
        if report.binary.is_none() {
            report.binary = Some(binary);
        }
    }
    Ok(report)
}

fn read_validated_ssr_artifact(out_dir: &Path) -> Result<crate::SsrRendererArtifact> {
    let artifact = crate::SsrRendererArtifact::read(&out_dir.join("server"))?;
    artifact.validate_published_styles(&out_dir.join("server"))?;
    if artifact.requires_default_shell() {
        let _ = std::fs::read_to_string(out_dir.join("index.html"))?;
    }
    for style in &artifact.stylesheets {
        if !out_dir.join("ssr-assets").join(style).is_file() {
            return Err(FerriteError::Build(format!(
                "missing published SSR style `{style}`; rebuild SSR output"
            )));
        }
    }
    Ok(artifact)
}

pub(crate) fn validate_embedded_ssr_standalone_inputs(
    opts: &StandaloneOptions,
    runtime: &ferrite_config::RuntimeConfig,
    base: &str,
) -> Result<()> {
    if !opts.embed_assets {
        return Err(FerriteError::Build(
            "SSR standalone requires embed_assets = true".into(),
        ));
    }
    if runtime.backend != "rquickjs" || !runtime.native_allow.is_empty() {
        return Err(FerriteError::Build(
            "SSR standalone requires the explicit rquickjs runtime without native addons".into(),
        ));
    }
    normalize_standalone_base(base)?;
    if opts.target.is_some() && std::env::var_os("FERRITE_STANDALONE_TEMPLATE").is_none() {
        return Err(FerriteError::Build(
            "cross-target SSR standalone requires FERRITE_STANDALONE_TEMPLATE pointing to a Ferrite executable built for that target; host packaging does not use --target".into(),
        ));
    }
    Ok(())
}

/// Generate a compiler-free SSR standalone executable using the current
/// Ferrite binary as the runtime template.
pub fn write_ssr_standalone_embedded_with_routes(
    out_dir: &Path,
    opts: &StandaloneOptions,
    runtime: &ferrite_config::RuntimeConfig,
    base: &str,
    routes: &ferrite_config::SsrConfig,
) -> Result<StandaloneReport> {
    routes.validate_routes()?;
    validate_embedded_ssr_standalone_inputs(opts, runtime, base)?;
    let base = normalize_standalone_base(base)?;
    let artifact = read_validated_ssr_artifact(out_dir)?;
    let artifact_bytes = serde_json::to_vec(&artifact).map_err(FerriteError::Json)?;
    let mut embedded_runtime = runtime.clone();
    embedded_runtime.backend = "rquickjs".into();
    let (binary, files, bytes) = write_embedded_binary(
        out_dir,
        &base,
        Some(crate::standalone_payload::EmbeddedSsr {
            artifact: artifact_bytes,
            runtime: embedded_runtime,
            routes: routes.clone(),
        }),
    )?;
    Ok(StandaloneReport {
        dir: out_dir.to_path_buf(),
        files,
        bytes,
        embedded_bytes: bytes,
        binary: Some(binary),
    })
}

struct SsrScaffold {
    main: String,
    dependency: String,
    artifact: Vec<u8>,
    sdk_lock: Option<Vec<u8>>,
    provenance: String,
}

/// Generate an embedded SSR standalone scaffold using an explicitly supplied
/// Ferrite SDK crate checkout. SDK sources are needed only when building it.
/// The resulting executable embeds the renderer and public assets.
pub fn write_ssr_standalone(
    out_dir: &Path,
    opts: &StandaloneOptions,
    sdk: &Path,
    runtime: &ferrite_config::RuntimeConfig,
    base: &str,
) -> Result<StandaloneReport> {
    write_ssr_standalone_with_routes(
        out_dir,
        opts,
        sdk,
        runtime,
        base,
        &ferrite_config::SsrConfig::default(),
    )
}

pub fn write_ssr_standalone_with_routes(
    out_dir: &Path,
    opts: &StandaloneOptions,
    sdk: &Path,
    runtime: &ferrite_config::RuntimeConfig,
    base: &str,
    routes: &ferrite_config::SsrConfig,
) -> Result<StandaloneReport> {
    routes.validate_routes()?;
    let sdk = validate_ssr_standalone_inputs(opts, sdk, runtime, base)?;
    let artifact = crate::SsrRendererArtifact::read(&out_dir.join("server"))?;
    artifact.validate_published_styles(&out_dir.join("server"))?;
    if artifact.requires_default_shell() {
        let _ = std::fs::read_to_string(out_dir.join("index.html"))?;
    }
    for style in &artifact.stylesheets {
        if !out_dir.join("ssr-assets").join(style).is_file() {
            return Err(FerriteError::Build(format!(
                "missing published SSR style `{style}`; rebuild SSR output"
            )));
        }
    }
    let sdk_lock = standalone_sdk_lock(&sdk)?;
    let provenance = serde_json::to_string_pretty(&serde_json::json!({
        "schema": 1,
        "sdk_package": "ferrite",
        "sdk_version": env!("CARGO_PKG_VERSION"),
        "sdk_manifest_hash": ferrite_core::Hash::of_bytes(&std::fs::read(sdk.join("Cargo.toml"))?).0,
        "source_lock_hash": sdk_lock.as_ref().map(|bytes| ferrite_core::Hash::of_bytes(bytes).0),
        "note": "SDK build inputs; source lock seeds standalone resolution. This is not a source signature or final binary attestation.",
    }))?;
    let runtime_json = serde_json::to_string(runtime).map_err(FerriteError::Json)?;
    let main = include_str!("ssr_standalone_main.rs.txt")
        .replace("__BASE__", &format!("{base:?}"))
        .replace("__RUNTIME_JSON__", &format!("{runtime_json:?}"))
        .replace(
            "__ROUTES_JSON__",
            &format!("{:?}", serde_json::to_string(routes)?),
        );
    let dependency = format!(
        "ferrite = {{ path = {}, version = \"={}\", features = [\"rquickjs\"] }}\nserde_json = \"1\"\n",
        serde_json::to_string(&sdk.to_string_lossy()).map_err(FerriteError::Json)?,
        env!("CARGO_PKG_VERSION")
    );
    write_standalone_scaffold(
        out_dir,
        opts,
        Some(SsrScaffold {
            main,
            dependency,
            artifact: serde_json::to_vec(&artifact).map_err(FerriteError::Json)?,
            sdk_lock,
            provenance,
        }),
    )
}

/// Seed the generated application from the explicitly selected SDK's lock.
/// This retains reviewed/yanked-but-locked dependency selections in offline
/// builds. A library SDK without a lock remains usable, with no locked-input claim.
fn standalone_sdk_lock(sdk: &Path) -> Result<Option<Vec<u8>>> {
    for directory in sdk.ancestors() {
        let manifest = directory.join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let parsed: toml::Value =
            toml::from_str(&std::fs::read_to_string(&manifest)?).map_err(|error| {
                FerriteError::Build(format!("invalid SDK workspace manifest: {error}"))
            })?;
        let lock = directory.join("Cargo.lock");
        if directory == sdk || parsed.get("workspace").is_some() {
            if lock.is_file() {
                let bytes = std::fs::read(&lock)?;
                let _: toml::Value =
                    toml::from_str(std::str::from_utf8(&bytes).map_err(|error| {
                        FerriteError::Build(format!("SDK lock is not UTF-8: {error}"))
                    })?)
                    .map_err(|error| {
                        FerriteError::Build(format!("invalid SDK Cargo.lock: {error}"))
                    })?;
                return Ok(Some(bytes));
            }
            if parsed.get("workspace").is_some() {
                return Ok(None);
            }
        }
    }
    Ok(None)
}

pub(crate) fn validate_ssr_standalone_inputs(
    opts: &StandaloneOptions,
    sdk: &Path,
    runtime: &ferrite_config::RuntimeConfig,
    base: &str,
) -> Result<PathBuf> {
    if !opts.embed_assets {
        return Err(FerriteError::Build(
            "SSR standalone currently requires embed_assets = true".into(),
        ));
    }
    if runtime.backend != "rquickjs" || !runtime.native_allow.is_empty() {
        return Err(FerriteError::Build(
            "SSR standalone requires the explicit rquickjs runtime without native addons".into(),
        ));
    }
    if !base.starts_with('/')
        || base.contains(['?', '#'])
        || base.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(FerriteError::Build(
            "SSR standalone base must be an absolute URL path without traversal/query/fragment"
                .into(),
        ));
    }
    let sdk = sdk.canonicalize().map_err(|error| {
        FerriteError::Build(format!(
            "cannot locate explicit Ferrite SDK {}: {error}",
            sdk.display()
        ))
    })?;
    if !sdk.join("Cargo.toml").is_file() || !sdk.join("src/lib.rs").is_file() {
        return Err(FerriteError::Build("explicit Ferrite SDK must be a crate source directory containing Cargo.toml and src/lib.rs".into()));
    }
    let manifest_path = sdk.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest_path)?;
    let manifest: toml::Value = toml::from_str(&text).map_err(|error| {
        FerriteError::Build(format!(
            "invalid Ferrite SDK manifest {}: {error}",
            manifest_path.display()
        ))
    })?;
    let name = manifest
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str);
    let version = manifest
        .get("package")
        .and_then(|package| package.get("version"))
        .and_then(toml::Value::as_str);
    if name != Some("ferrite") || version != Some(env!("CARGO_PKG_VERSION")) {
        return Err(FerriteError::Build(format!(
            "incompatible Ferrite SDK {}: expected package ferrite version {}; found name {name:?}, version {version:?}. Select the matching SDK crate with an explicit package version",
            sdk.display(), env!("CARGO_PKG_VERSION")
        )));
    }
    if manifest
        .get("features")
        .and_then(|features| features.get("rquickjs"))
        .and_then(toml::Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return Err(FerriteError::Build(format!(
            "Ferrite SDK {} must expose a nonempty rquickjs feature for embedded SSR",
            sdk.display()
        )));
    }
    Ok(sdk)
}

/// Existing generated trees must not redirect any write or Cargo output.
fn reject_scaffold_symlinks(root: &Path) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            return Err(FerriteError::Build(format!("standalone scaffold must not contain symlinks: {}; select an ordinary output directory", path.display())));
        }
        if metadata.is_dir() {
            for entry in std::fs::read_dir(&path)? {
                stack.push(entry?.path());
            }
        }
    }
    Ok(())
}

fn write_standalone_scaffold(
    out_dir: &Path,
    opts: &StandaloneOptions,
    ssr: Option<SsrScaffold>,
) -> Result<StandaloneReport> {
    let final_dir = out_dir.join(SCAFFOLD_DIR);
    reject_scaffold_symlinks(&final_dir)?;
    let staging = tempfile::Builder::new()
        .prefix(".ferrite-scaffold-")
        .tempdir_in(out_dir)?;
    let mut report = write_standalone_staged(out_dir, staging.path(), opts, ssr)?;
    let backup = tempfile::Builder::new()
        .prefix(".ferrite-scaffold-backup-")
        .tempdir_in(out_dir)?;
    let old = backup.path().join("previous");
    let had_previous = final_dir.exists();
    if had_previous {
        std::fs::rename(&final_dir, &old)?;
    }
    if let Err(error) = std::fs::rename(staging.path(), &final_dir) {
        if had_previous {
            if let Err(restore) = std::fs::rename(&old, &final_dir) {
                let retained = backup.keep();
                return Err(FerriteError::Build(format!("scaffold publication failed: {error}; restoring previous scaffold failed: {restore}; previous files retained at {}", retained.display())));
            }
        }
        return Err(error.into());
    }
    report.dir = final_dir;
    Ok(report)
}

fn write_standalone_staged(
    out_dir: &Path,
    dir: &Path,
    opts: &StandaloneOptions,
    ssr: Option<SsrScaffold>,
) -> Result<StandaloneReport> {
    // Never embed a previous scaffold into the next one.
    let ssr_bytes = ssr.as_ref().map_or(0, |ssr| ssr.artifact.len() as u64);
    let ssr_files = usize::from(ssr.is_some());
    let assets = collect_assets(out_dir)?;
    let bytes: u64 = assets
        .values()
        .map(|path| path.metadata().map(|meta| meta.len()).unwrap_or(0))
        .sum::<u64>()
        + ssr_bytes;
    std::fs::create_dir_all(dir.join("src"))?;
    let mut embedded_bytes = ssr_bytes;
    if opts.embed_assets {
        let embed_dir = dir.join(".embed");
        if opts.compress_assets {
            // Fresh gzips: stale files would shadow changed outputs.
            if embed_dir.exists() {
                std::fs::remove_dir_all(&embed_dir)?;
            }
            std::fs::create_dir_all(&embed_dir)?;
        }
        let mut entries = Vec::new();
        for (index, (web, path)) in assets.iter().enumerate() {
            let raw = std::fs::read(path)?;
            if opts.compress_assets {
                let gz = gzip(&raw);
                embedded_bytes += gz.len() as u64;
                let name = format!("{index}.gz");
                std::fs::write(embed_dir.join(&name), &gz)?;
                entries.push((web.clone(), format!("../.embed/{name}"), true));
            } else {
                embedded_bytes += raw.len() as u64;
                let rel = path
                    .strip_prefix(out_dir)
                    .map_err(|error| {
                        FerriteError::Build(format!(
                            "cannot relativize {}: {error}",
                            path.display()
                        ))
                    })?
                    .to_string_lossy()
                    .replace('\\', "/");
                entries.push((web.clone(), format!("../../{rel}"), false));
            }
        }
        std::fs::write(
            dir.join("src/assets.rs"),
            render_assets_rs(&entries, opts.compress_assets),
        )?;
    }
    let mut cargo = render_cargo_toml(opts.embed_assets, opts.embed_assets && opts.compress_assets);
    let main = if let Some(ssr) = ssr {
        cargo.push_str(&ssr.dependency);
        std::fs::write(dir.join("src/renderer.json"), &ssr.artifact)?;
        if let Some(lock) = &ssr.sdk_lock {
            std::fs::write(dir.join("Cargo.lock"), lock)?;
        }
        std::fs::write(dir.join("SDK-PROVENANCE.json"), &ssr.provenance)?;
        ssr.main
    } else {
        render_main_rs(opts.embed_assets)
    };
    cargo.push_str("\n[workspace]\n");
    std::fs::write(dir.join("Cargo.toml"), cargo)?;
    std::fs::write(dir.join("src/main.rs"), main)?;
    let binary = match opts.target.as_deref() {
        Some(target) => {
            let built = cargo_build(dir, target, opts.cargo.as_deref())?;
            let file = built
                .file_name()
                .map(|name| format!("{APP_NAME}-{target}-{}", name.to_string_lossy()))
                .unwrap_or_else(|| format!("{APP_NAME}-{target}"));
            let dest = prepare_standalone_binary_dir(out_dir)?.join(file);
            publish_binary(&built, &dest)?;
            Some(dest)
        }
        None => None,
    };
    std::fs::write(dir.join("STANDALONE.md"), render_readme(opts, &binary))?;
    std::fs::write(dir.join("Dockerfile"), render_dockerfile(opts))?;
    Ok(StandaloneReport {
        dir: dir.to_path_buf(),
        files: assets.len() + ssr_files,
        bytes,
        embedded_bytes,
        binary,
    })
}

/// Publish a complete executable with same-directory atomic replacement.
/// A concurrent publisher fails explicitly and every pre-publication error
/// preserves the previous binary. Permissions and file contents are synced.
fn publish_binary(source: &Path, destination: &Path) -> Result<()> {
    let source_metadata = std::fs::symlink_metadata(source)?;
    if !source_metadata.is_file() || source_metadata.file_type().is_symlink() {
        return Err(FerriteError::Build(
            "compiled binary must be an ordinary file".into(),
        ));
    }
    let _publication = crate::ssg::PublicationLock::acquire(destination)?;
    if std::fs::symlink_metadata(destination)
        .is_ok_and(|metadata| metadata.file_type().is_symlink() || !metadata.is_file())
    {
        return Err(FerriteError::Build(
            "binary destination must be an ordinary file".into(),
        ));
    }
    let staged =
        tempfile::NamedTempFile::new_in(destination.parent().expect("publication parent"))?;
    std::fs::copy(source, staged.path())?;
    staged.as_file().sync_all()?;
    staged.persist(destination).map_err(|error| {
        FerriteError::Build(format!("cannot atomically publish binary: {error}"))
    })?;
    Ok(())
}

fn render_readme(opts: &StandaloneOptions, binary: &Option<PathBuf>) -> String {
    let mut out = String::from("# Standalone deployment\n\n");
    if opts.embed_assets {
        out.push_str(&format!(
            "The server binary embeds every output file{}: deploy the binary \
             alone, no `dist/` needed.\n\n",
            if opts.compress_assets {
                " (gzipped)"
            } else {
                ""
            }
        ));
    } else {
        out.push_str(
            "The server binary serves the sibling `dist/` output: deploy the \
             binary next to it.\n\n",
        );
    }
    out.push_str("```bash\ncd standalone\ncargo build --release\nPORT=8080 ./target/release/ferrite-app\n```\n");
    if let Some(target) = opts.target.as_deref() {
        out.push_str(&format!(
            "\nBuilt for `{target}` via `cargo build --release --target {target}`.\n"
        ));
    }
    if let Some(binary) = binary {
        out.push_str(&format!(
            "\nPrebuilt artifact: `{}`.\n",
            binary
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        ));
    }
    out.push_str("\nOr with Docker (`docker build -f Dockerfile ..` from this directory).\n");
    out
}

fn render_dockerfile(opts: &StandaloneOptions) -> String {
    if opts.embed_assets {
        String::from(
            "FROM debian:stable-slim AS runtime\n\
             WORKDIR /srv\n\
             COPY target/release/ferrite-app /srv/ferrite-app\n\
             ENV HOST=0.0.0.0 PORT=8080\n\
             EXPOSE 8080\n\
             ENTRYPOINT [\"/srv/ferrite-app\"]\n",
        )
    } else {
        String::from(
            "FROM debian:stable-slim AS runtime\n\
             WORKDIR /srv\n\
             COPY ../assets ./assets\n\
             COPY ../index.html ../manifest.json ./\n\
             COPY target/release/ferrite-app /srv/ferrite-app\n\
             ENV HOST=0.0.0.0 PORT=8080\n\
             EXPOSE 8080\n\
             ENTRYPOINT [\"/srv/ferrite-app\"]\n",
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use super::*;

    fn options() -> StandaloneOptions {
        StandaloneOptions {
            embed_assets: true,
            compress_assets: true,
            target: None,
            cargo: None,
        }
    }

    static FIXTURE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn unique_dir(prefix: &str) -> PathBuf {
        let seq = FIXTURE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()))
    }

    fn dist_fixture() -> PathBuf {
        let dir = unique_dir("ferrite-pkg");
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<!doctype html><html></html>\n").unwrap();
        std::fs::write(dir.join("assets").join("a-1.js"), "console.log(1);\n").unwrap();
        dir
    }

    #[test]
    fn mime_types() {
        assert_eq!(content_type_for("/a.js"), "text/javascript; charset=utf-8");
        assert_eq!(content_type_for("/a.css"), "text/css; charset=utf-8");
        assert_eq!(content_type_for("/index.html"), "text/html; charset=utf-8");
        assert_eq!(content_type_for("/x.wasm"), "application/wasm");
        assert_eq!(content_type_for("/nope.bin"), "application/octet-stream");
    }

    #[test]
    fn collect_skips_scaffold() {
        let dir = dist_fixture();
        std::fs::create_dir_all(dir.join("standalone").join("src")).unwrap();
        std::fs::write(dir.join("standalone").join("x"), "y").unwrap();
        let assets = collect_assets(&dir).unwrap();
        assert_eq!(assets.len(), 2);
        assert!(assets.contains_key("/index.html"));
        assert!(assets.contains_key("/assets/a-1.js"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gzip_roundtrips() {
        let raw = b"hello world, hello world, hello world\n".repeat(20);
        let gz = gzip(&raw);
        assert!(gz.len() < raw.len());
        let mut decoder = flate2::read::GzDecoder::new(gz.as_slice());
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).unwrap();
        assert_eq!(out, raw);
    }

    #[test]
    fn assets_rs_embeds_entries() {
        let code = render_assets_rs(
            &[
                (
                    "/index.html".to_string(),
                    "../index.html".to_string(),
                    false,
                ),
                ("/a.css".to_string(), "../.embed/1.gz".to_string(), true),
            ],
            true,
        );
        assert!(code.contains("path: \"/index.html\""), "{code}");
        assert!(code.contains("include_bytes!(\"../index.html\")"), "{code}");
        assert!(
            code.contains("include_bytes!(\"../.embed/1.gz\")"),
            "{code}"
        );
        assert!(code.contains("GzDecoder"), "{code}");
        let plain = render_assets_rs(&[], false);
        assert!(!plain.contains("GzDecoder"), "{plain}");
    }

    #[test]
    fn triples_validate() {
        assert!(validate_triple("x86_64-unknown-linux-musl").is_ok());
        assert!(validate_triple("aarch64-apple-darwin").is_ok());
        for bad in ["", "x", "../evil", "a/b-c", "a b-c", "a.c-d", "x--y;rm"] {
            assert!(validate_triple(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn missing_target_fails_loudly() {
        let error = validate_triple("not a triple").unwrap_err();
        assert!(
            error.to_string().contains("invalid target triple"),
            "{error}"
        );
    }

    #[test]
    fn failed_scaffold_build_preserves_previous_scaffold() {
        let output = tempfile::tempdir().unwrap();
        let previous = output.path().join(SCAFFOLD_DIR);
        std::fs::create_dir(&previous).unwrap();
        std::fs::write(previous.join("Cargo.toml"), "previous manifest").unwrap();
        std::fs::write(output.path().join("index.html"), "shell").unwrap();
        let mut opts = options();
        opts.target = Some("not-a-valid-target".into());
        assert!(write_standalone(output.path(), &opts).is_err());
        assert_eq!(
            std::fs::read_to_string(previous.join("Cargo.toml")).unwrap(),
            "previous manifest"
        );
        assert!(!previous.join("src").exists());
        assert_eq!(std::fs::read_dir(output.path()).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn scaffold_symlinks_preserve_external_and_existing_files() {
        use std::os::unix::fs::symlink;
        for directory in [false, true] {
            let output = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let scaffold = output.path().join(SCAFFOLD_DIR);
            std::fs::create_dir_all(scaffold.join("src")).unwrap();
            std::fs::write(output.path().join("index.html"), "shell").unwrap();
            std::fs::write(scaffold.join("Cargo.toml"), "existing manifest").unwrap();
            std::fs::write(outside.path().join("main.rs"), "private source").unwrap();
            if directory {
                symlink(outside.path(), scaffold.join(".embed")).unwrap();
            } else {
                symlink(outside.path().join("main.rs"), scaffold.join("src/main.rs")).unwrap();
            }
            let error = write_standalone(output.path(), &options()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("scaffold must not contain symlinks"),
                "{error}"
            );
            assert_eq!(
                std::fs::read_to_string(outside.path().join("main.rs")).unwrap(),
                "private source"
            );
            assert_eq!(
                std::fs::read_to_string(scaffold.join("Cargo.toml")).unwrap(),
                "existing manifest"
            );
            assert!(!scaffold.join("src/assets.rs").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn asset_symlinks_fail_before_scaffold_writes() {
        use std::os::unix::fs::symlink;
        for directory in [false, true] {
            let output = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("secret"), "private").unwrap();
            let target = if directory {
                outside.path().to_path_buf()
            } else {
                outside.path().join("secret")
            };
            symlink(target, output.path().join("escape")).unwrap();
            let error = write_standalone(output.path(), &options()).unwrap_err();
            assert!(
                error.to_string().contains("must not contain symlinks"),
                "{error}"
            );
            assert!(!output.path().join(SCAFFOLD_DIR).exists());
            assert_eq!(
                std::fs::read_to_string(outside.path().join("secret")).unwrap(),
                "private"
            );
        }
    }

    #[test]
    fn incompatible_sdk_fails_without_writing_scaffold() {
        for (manifest, expected) in [
            (
                "[package]\nname='other'\nversion='0.1.0'",
                "incompatible Ferrite SDK",
            ),
            (
                "[package]\nname='ferrite'\nversion='999.0.0'",
                "incompatible Ferrite SDK",
            ),
            (
                "[package]\nname='ferrite'\nversion='0.1.0'",
                "nonempty rquickjs feature",
            ),
            ("not a valid manifest = [", "invalid Ferrite SDK manifest"),
        ] {
            let sdk = tempfile::tempdir().unwrap();
            std::fs::create_dir(sdk.path().join("src")).unwrap();
            std::fs::write(sdk.path().join("src/lib.rs"), "").unwrap();
            std::fs::write(sdk.path().join("Cargo.toml"), manifest).unwrap();
            let output = tempfile::tempdir().unwrap();
            let runtime = ferrite_config::RuntimeConfig {
                backend: "rquickjs".into(),
                ..Default::default()
            };
            let error = write_ssr_standalone(output.path(), &options(), sdk.path(), &runtime, "/")
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!output.path().join(SCAFFOLD_DIR).exists());
        }
    }

    #[test]
    fn ssr_scaffold_embeds_validated_artifact_with_explicit_sdk() {
        let temp = tempfile::tempdir().unwrap();
        let fixture = std::env::var_os("FERRITE_STANDALONE_SSR_FIXTURE")
            .map(PathBuf::from)
            .unwrap_or_else(|| temp.path().to_path_buf());
        std::fs::create_dir_all(fixture.join("server")).unwrap();
        std::fs::write(
            fixture.join("index.html"),
            "<html><head></head><body><!--ssr-outlet--></body></html>",
        )
        .unwrap();
        std::fs::write(fixture.join("client.js"), "globalThis.client = true;").unwrap();
        let artifact = crate::SsrRendererArtifact { documents: Vec::new(),
            version: 1, graph: ferrite_runtime::CompiledModuleGraph { entry: "/entry.js".into(), modules: vec![ferrite_runtime::CompiledModule {
                id: "/entry.js".into(), code: "export function render(url, request) { return { html: `<h1>standalone ${request.method} ${url}</h1>`, status: 202, headers: [['x-renderer','standalone']] }; }".into(), url: None,
            }] }, stylesheets: Vec::new(), client_stylesheets: Vec::new(),
        };
        std::fs::write(
            fixture.join("server/renderer.json"),
            serde_json::to_vec(&artifact).unwrap(),
        )
        .unwrap();
        let runtime = ferrite_config::RuntimeConfig {
            backend: "rquickjs".into(),
            ..Default::default()
        };
        let report = write_ssr_standalone(
            &fixture,
            &options(),
            Path::new(env!("CARGO_MANIFEST_DIR")),
            &runtime,
            "/app/",
        )
        .unwrap();
        assert_eq!(report.files, 3);
        let sdk_lock = standalone_sdk_lock(Path::new(env!("CARGO_MANIFEST_DIR")))
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(report.dir.join("Cargo.lock")).unwrap(),
            sdk_lock
        );
        let provenance: serde_json::Value =
            serde_json::from_slice(&std::fs::read(report.dir.join("SDK-PROVENANCE.json")).unwrap())
                .unwrap();
        assert_eq!(
            provenance["source_lock_hash"],
            ferrite_core::Hash::of_bytes(&sdk_lock).0
        );
        assert!(provenance["sdk_manifest_hash"].is_string());
        let main = std::fs::read_to_string(report.dir.join("src/main.rs")).unwrap();
        assert!(
            main.contains("include_bytes!(\"renderer.json\")")
                && main.contains("into_streaming_adapter")
        );
        assert!(!main.contains("__BASE__") && !main.contains("__RUNTIME_JSON__"));
        let embedded = std::fs::read(report.dir.join("src/renderer.json")).unwrap();
        crate::SsrRendererArtifact::from_bytes(&embedded).unwrap();
        let assets = std::fs::read_to_string(report.dir.join("src/assets.rs")).unwrap();
        assert!(!assets.contains("/server/"), "{assets}");
        let cargo = std::fs::read_to_string(report.dir.join("Cargo.toml")).unwrap();
        assert!(cargo.contains("features = [\"rquickjs\"]") && cargo.contains("[workspace]"));
    }

    #[test]
    fn scaffold_embeds_and_reports() {
        let dir = dist_fixture();
        std::fs::write(dir.join("ferrite-app-logo.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join(APP_NAME), "public asset, not a generated binary").unwrap();
        let report = write_standalone(&dir, &options()).unwrap();
        assert_eq!(report.files, 4);
        let binary = report.binary.expect("embedded runtime binary");
        assert!(binary.is_file());
        assert!(!binary.starts_with(&dir));
        assert_eq!(
            std::fs::read_to_string(dir.join(APP_NAME)).unwrap(),
            "public asset, not a generated binary"
        );
        let payload =
            crate::standalone_payload::decode_executable_payload(&std::fs::read(binary).unwrap())
                .unwrap()
                .expect("embedded payload");
        assert!(payload.ssr.is_none());
        assert!(payload.assets.contains_key("/index.html"));
        assert!(payload.assets.contains_key("/assets/a-1.js"));
        assert!(report.dir.join("Cargo.toml").is_file());
        assert!(report.dir.join("src/main.rs").is_file());
        let assets = std::fs::read_to_string(report.dir.join("src/assets.rs")).unwrap();
        assert!(assets.contains("/index.html"), "{assets}");
        assert!(assets.contains("/assets/a-1.js"), "{assets}");
        assert!(report.dir.join(".embed/0.gz").is_file());
        assert!(report.dir.join("Dockerfile").is_file());
        // Second run refreshes gzips instead of stacking stale ones.
        let report = write_standalone(&dir, &options()).unwrap();
        assert_eq!(report.files, 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn relative_static_base_is_embedded_as_root() {
        let dir = dist_fixture();
        let report = write_standalone_with_base(&dir, &options(), "./").unwrap();
        let binary = report.binary.expect("embedded runtime binary");
        let payload =
            crate::standalone_payload::decode_executable_payload(&std::fs::read(binary).unwrap())
                .unwrap()
                .expect("embedded payload");
        assert_eq!(payload.base, "/");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uninstalled_target_fails_loudly() {
        let dir = dist_fixture();
        let mut opts = options();
        opts.target = Some("mips-unknown-linux-nonexistent".to_string());
        let error = write_standalone(&dir, &opts).unwrap_err();
        assert!(
            error.to_string().contains("not installed")
                || error.to_string().contains("target-list"),
            "{error}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fake_toolchain_builds_and_copies() {
        let dir = dist_fixture();
        let tools = unique_dir("ferrite-pkg-tools");
        std::fs::create_dir_all(&tools).unwrap();
        // Fake rustup: claims the triple installed.
        std::fs::write(
            tools.join("rustup"),
            "#!/bin/sh\necho fake-unknown-linux-fake\n",
        )
        .unwrap();
        // Fake cargo: records args, fabricates the binary.
        std::fs::write(
            tools.join("cargo"),
            "#!/bin/sh\necho \"$@\" > \"$FERRITE_ARGS\"\nmkdir -p target/fake-unknown-linux-fake/release\nprintf '#!/bin/sh\\n' > target/fake-unknown-linux-fake/release/ferrite-app\n",
        )
        .unwrap();
        for tool in ["rustup", "cargo"] {
            use std::os::unix::fs::PermissionsExt as _;
            let path = tools.join(tool);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let args_file = tools.join("args.txt");
        // Serialized: no other test in this process resolves toolchains.
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap();
        let saved_path = std::env::var_os("PATH");
        unsafe {
            std::env::set_var("FERRITE_ARGS", &args_file);
            std::env::set_var(
                "PATH",
                format!("{}:{}", tools.display(), std::env::var("PATH").unwrap()),
            );
        }
        let mut opts = options();
        opts.target = Some("fake-unknown-linux-fake".to_string());
        let report = write_standalone(&dir, &opts).unwrap();
        unsafe {
            std::env::remove_var("FERRITE_ARGS");
            if let Some(path) = saved_path {
                std::env::set_var("PATH", path);
            }
        }
        drop(_guard);
        let args = std::fs::read_to_string(&args_file).unwrap();
        assert!(args.contains("--target fake-unknown-linux-fake"), "{args}");
        assert!(args.contains("--release"), "{args}");
        let binary = report.binary.expect("binary");
        assert!(binary.is_file(), "{}", binary.display());
        assert!(binary
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("fake-unknown-linux-fake"));
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&tools).unwrap();
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    #[test]
    fn complete_binary_replacement_preserves_permissions_and_failure_preserves_previous() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("compiled");
        let target = directory.path().join("app");
        std::fs::write(&source, "complete executable").unwrap();
        std::fs::write(&target, "previous").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        publish_binary(&source, &target).unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "complete executable"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o755
            );
        }
        assert!(publish_binary(&directory.path().join("missing"), &target).is_err());
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "complete executable"
        );
        let _lock = crate::ssg::PublicationLock::acquire(&target).unwrap();
        assert!(publish_binary(&source, &target)
            .unwrap_err()
            .to_string()
            .contains("publication lock"));
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "complete executable"
        );
    }
    #[cfg(unix)]
    #[test]
    fn binary_publication_refuses_redirected_destinations() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("compiled");
        let external = directory.path().join("external");
        let link = directory.path().join("app");
        std::fs::write(&source, "new").unwrap();
        std::fs::write(&external, "preserved").unwrap();
        std::os::unix::fs::symlink(&external, &link).unwrap();
        assert!(publish_binary(&source, &link).is_err());
        assert_eq!(std::fs::read_to_string(&external).unwrap(), "preserved");
    }
}
