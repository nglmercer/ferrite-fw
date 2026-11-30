//! SSR adapters.

use crate::request::*;
use ferrite_config::ResolvedConfig;
use ferrite_core::FerriteError;
use ferrite_core::Result;
use ferrite_runtime::runtime_for_backend;
use ferrite_runtime::JsRuntime;
use ferrite_runtime::JsValue;
use ferrite_runtime::RuntimeEnvironment;
use ferrite_runtime::{CompiledModule, CompiledModuleGraph};
use std::sync::Arc;

/// Framework SSR adapter (§46).
#[async_trait::async_trait]
pub trait SsrAdapter: Send + Sync {
    /// Render a request to a response.
    async fn render(&self, request: SsrHttpRequest, context: SsrContext) -> Result<SsrResponse>;
}

/// Closure-based adapter for custom renderers.
pub struct FnAdapter<F> {
    /// Render function.
    handler: F,
}

impl<F> FnAdapter<F> {
    /// Wrap a render closure.
    #[must_use]
    pub fn new(handler: F) -> Self {
        Self { handler }
    }
}

#[async_trait::async_trait]
impl<F, Fut> SsrAdapter for FnAdapter<F>
where
    F: Fn(SsrHttpRequest, SsrContext) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<SsrResponse>> + Send,
{
    async fn render(&self, request: SsrHttpRequest, context: SsrContext) -> Result<SsrResponse> {
        (self.handler)(request, context).await
    }
}

/// Static-shell adapter: serves an HTML shell with preload injection.
#[derive(Debug, Clone)]
pub struct StaticShellAdapter {
    /// HTML shell (`<!--ssr-outlet-->` marks the app outlet).
    pub shell: String,
}

#[async_trait::async_trait]
impl SsrAdapter for StaticShellAdapter {
    async fn render(&self, _request: SsrHttpRequest, context: SsrContext) -> Result<SsrResponse> {
        Ok(SsrResponse::html(inject_shell(
            &self.shell,
            "",
            &context.preload,
        )))
    }
}

/// Inject a rendered body plus preload tags into an HTML shell.
pub(crate) fn inject_shell(shell: &str, body: &str, preload_files: &[String]) -> String {
    let mut preload = String::new();
    for file in preload_files {
        let path = file.split(['?', '#']).next().unwrap_or(file);
        let escaped = file
            .replace('&', "&amp;")
            .replace('"', "&quot;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\'', "&#39;");
        let query = file
            .split('#')
            .next()
            .unwrap_or(file)
            .split_once('?')
            .map(|(_, query)| query)
            .unwrap_or("");
        let generated_style = query.split('&').any(|part| part == "direct")
            && query.split('&').any(|part| {
                part.strip_prefix("ferrite-style=").is_some_and(|index| {
                    !index.is_empty()
                        && index.bytes().all(|byte| byte.is_ascii_digit())
                        && index.parse::<usize>().is_ok()
                })
            });
        if path.ends_with(".css") || generated_style {
            preload.push_str(&format!("<link rel=\"stylesheet\" href=\"{escaped}\">\n"));
        } else if path.ends_with(".js") {
            preload.push_str(&format!(
                "<link rel=\"modulepreload\" href=\"{escaped}\">\n"
            ));
        }
    }
    shell
        .replace("<!--ssr-outlet-->", body)
        .replace("</head>", &format!("{preload}</head>"))
}

/// SSR adapter backed by an embedded JS runtime (§20, §46).
///
/// Evaluates the entry module, calls its `render` export with the request
/// URL, and serves the returned HTML string — injected into `shell` when
/// set. Evaluation runs per request (dev usage); production SSR should
/// cache or pre-render. Build with [`JsSsrAdapter::from_resolved`] so the
/// `[runtime]` backend, budgets, and native allowlist are honored.
pub struct JsSsrAdapter {
    runtime: Arc<dyn JsRuntime>,
    render_lock: tokio::sync::Mutex<()>,
    module: CompiledModule,
    graph: Option<CompiledModuleGraph>,
    export: String,
    shell: Option<String>,
    streaming: bool,
    relative_base_assets: bool,
}

impl JsSsrAdapter {
    /// Wrap an explicit runtime and entry module.
    #[must_use]
    pub fn new(runtime: Arc<dyn JsRuntime>, module: CompiledModule) -> Self {
        Self {
            runtime,
            render_lock: tokio::sync::Mutex::new(()),
            module,
            graph: None,
            export: "render".to_string(),
            shell: None,
            streaming: false,
            relative_base_assets: false,
        }
    }

    /// Wrap an explicit runtime and a validated compiled graph.
    pub fn new_graph(runtime: Arc<dyn JsRuntime>, graph: CompiledModuleGraph) -> Result<Self> {
        graph.validate()?;
        let entry = graph
            .modules
            .iter()
            .find(|module| module.id == graph.entry)
            .expect("validated graph entry")
            .clone();
        let mut adapter = Self::new(runtime, entry);
        adapter.graph = Some(graph);
        Ok(adapter)
    }

    /// Build from resolved config.
    ///
    /// The `rquickjs` backend maps the configured request timeout onto the
    /// worker; every other name goes through [`runtime_for_backend`]
    /// (unknown or unavailable backends fail loudly at render, never silently).
    #[must_use]
    pub fn from_resolved(resolved: &ResolvedConfig, module: CompiledModule) -> Self {
        Self::new(Self::runtime_for_resolved(resolved), module)
            .with_streaming(resolved.ssr.streaming)
    }

    /// Create one configured runtime shared by route/document adapters.
    pub fn runtime_for_resolved(resolved: &ResolvedConfig) -> Arc<dyn JsRuntime> {
        #[cfg(feature = "rquickjs")]
        if resolved.runtime.backend == "rquickjs"
            && (resolved.runtime.max_call_depth != 0
                || resolved.runtime.max_jobs_per_drain != 0
                || !matches!(resolved.runtime.fuel_budget, 0 | u64::MAX)
                || !matches!(resolved.runtime.loop_budget, 0 | u64::MAX))
        {
            return Arc::new(ferrite_runtime::UnavailableRuntime {
                backend: "rquickjs does not implement napi-vm call-depth/job/fuel/loop limits; use request_timeout_ms, queue_capacity and max_request_bytes".into(),
            });
        }
        #[cfg(feature = "rquickjs")]
        if resolved.runtime.backend == "rquickjs" && !resolved.runtime.native_allow.is_empty() {
            return Arc::new(ferrite_runtime::UnavailableRuntime {
                backend: format!(
                    "rquickjs native addon `{}` is unsupported; native .node loading was removed with napi-vm",
                    resolved.runtime.native_allow[0]
                ),
            });
        }
        #[cfg(feature = "rquickjs")]
        if resolved.runtime.backend == "rquickjs" {
            return Arc::new(ferrite_runtime::quickjs::QuickJsRuntime::new(
                ferrite_runtime::quickjs::QuickJsOptions {
                    request_timeout_ms: resolved.runtime.request_timeout_ms,
                    queue_capacity: resolved.runtime.queue_capacity,
                    max_request_bytes: resolved.runtime.max_request_bytes,
                },
            ));
        }
        runtime_for_backend(&resolved.runtime.backend)
    }

    /// Build from an explicitly compiled graph and the configured runtime.
    /// No dependency is compiled or substituted by this adapter.
    pub fn from_resolved_graph(
        resolved: &ResolvedConfig,
        graph: CompiledModuleGraph,
    ) -> Result<Self> {
        graph.validate()?;
        let entry = graph
            .modules
            .iter()
            .find(|module| module.id == graph.entry)
            .expect("validated graph entry")
            .clone();
        let mut adapter = Self::from_resolved(resolved, entry);
        adapter.graph = Some(graph);
        Ok(adapter)
    }

    /// Replace the compiled graph while retaining the explicitly selected runtime.
    /// Callers must serialize replacement and rendering for a shared adapter.
    pub fn replace_graph(&mut self, graph: CompiledModuleGraph) -> Result<()> {
        graph.validate()?;
        self.graph = Some(graph);
        Ok(())
    }

    /// Call a different export instead of `render`.
    #[must_use]
    pub fn with_export(mut self, export: impl Into<String>) -> Self {
        self.export = export.into();
        self
    }

    /// Select a pull stream; unsupported runtimes return an explicit error.
    #[must_use]
    pub fn with_streaming(mut self, streaming: bool) -> Self {
        self.streaming = streaming;
        self
    }

    /// Inject rendered HTML into a shell (`<!--ssr-outlet-->` outlet).
    #[must_use]
    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = Some(shell.into());
        self
    }

    /// Rewrite generated `./` shell and preload URLs for the document depth.
    /// This is used only for relative-base output; absolute bases are already
    /// independent of the route at which the document is served.
    #[must_use]
    pub fn with_relative_base_assets(mut self, enabled: bool) -> Self {
        self.relative_base_assets = enabled;
        self
    }
}

fn document_depth(uri: &str) -> usize {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .count();
    if segments == 0 {
        0
    } else if path.ends_with('/') {
        segments
    } else {
        segments - 1
    }
}

fn depth_prefix(depth: usize) -> String {
    if depth == 0 {
        "./".into()
    } else {
        "../".repeat(depth)
    }
}

fn rewrite_relative_url(value: &str, depth: usize) -> String {
    value
        .strip_prefix("./")
        .map(|suffix| format!("{}{suffix}", depth_prefix(depth)))
        .unwrap_or_else(|| value.to_string())
}

fn rewrite_relative_preloads(files: &[String], depth: usize) -> Vec<String> {
    files
        .iter()
        .map(|file| rewrite_relative_url(file, depth))
        .collect()
}

fn tag_end(tag: &str) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in tag.bytes().enumerate().skip(1) {
        if let Some(expected) = quote {
            if byte == expected {
                quote = None;
            }
        } else if matches!(byte, b'"' | b'\'') {
            quote = Some(byte);
        } else if byte == b'>' {
            return Some(index);
        }
    }
    None
}

fn ascii_eq_prefix(bytes: &[u8], index: usize, name: &str) -> bool {
    bytes
        .get(index..index + name.len())
        .is_some_and(|value| value.eq_ignore_ascii_case(name.as_bytes()))
}

fn attribute_at(bytes: &[u8], index: usize) -> Option<usize> {
    for name in ["src", "href"] {
        if ascii_eq_prefix(bytes, index, name) {
            let mut end = index + name.len();
            while bytes.get(end).is_some_and(u8::is_ascii_whitespace) {
                end += 1;
            }
            if bytes.get(end) == Some(&b'=') {
                return Some(end + 1);
            }
        }
    }
    None
}

fn rewrite_tag_urls(tag: &str, depth: usize) -> String {
    let bytes = tag.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_quote = None;
    while index < bytes.len() {
        if let Some(quote) = in_quote {
            output.push(bytes[index]);
            if bytes[index] == quote {
                in_quote = None;
            }
            index += 1;
            continue;
        }
        if matches!(bytes[index], b'"' | b'\'') {
            in_quote = Some(bytes[index]);
            output.push(bytes[index]);
            index += 1;
            continue;
        }
        if bytes[index].is_ascii_whitespace() {
            let mut attribute = index;
            while bytes.get(attribute).is_some_and(u8::is_ascii_whitespace) {
                attribute += 1;
            }
            if let Some(value_start) = attribute_at(bytes, attribute) {
                output.extend_from_slice(&bytes[index..value_start]);
                index = value_start;
                while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
                    output.push(bytes[index]);
                    index += 1;
                }
                let (end, quoted_value) = match bytes.get(index) {
                    Some(b'"' | b'\'') => {
                        let quote = bytes[index];
                        output.push(quote);
                        index += 1;
                        let end = bytes[index..]
                            .iter()
                            .position(|byte| *byte == quote)
                            .map(|offset| index + offset)
                            .unwrap_or(bytes.len());
                        (end, true)
                    }
                    _ => {
                        let end = bytes[index..]
                            .iter()
                            .position(|byte| byte.is_ascii_whitespace() || *byte == b'>')
                            .map(|offset| index + offset)
                            .unwrap_or(bytes.len());
                        (end, false)
                    }
                };
                if let Ok(value) = std::str::from_utf8(&bytes[index..end]) {
                    output.extend_from_slice(rewrite_relative_url(value, depth).as_bytes());
                } else {
                    output.extend_from_slice(&bytes[index..end]);
                }
                if quoted_value && end < bytes.len() {
                    output.push(bytes[end]);
                    index = end + 1;
                } else {
                    index = end;
                }
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(output).expect("rewritten HTML attribute remains UTF-8")
}

fn is_base_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'<' || bytes[1] == b'/' {
        return false;
    }
    let mut end = 1;
    while bytes
        .get(end)
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
    {
        end += 1;
    }
    bytes
        .get(1..end)
        .is_some_and(|name| name.eq_ignore_ascii_case(b"base"))
}

fn rewrite_relative_shell_urls(shell: &str, depth: usize) -> String {
    let mut output = String::with_capacity(shell.len());
    let mut remaining = shell;
    while let Some(start) = remaining.find('<') {
        output.push_str(&remaining[..start]);
        let tag = &remaining[start..];
        let Some(end) = tag_end(tag) else {
            output.push_str(tag);
            return output;
        };
        let tag_text = &tag[..=end];
        if is_base_tag(tag_text) {
            output.push_str(tag_text);
        } else {
            output.push_str(&rewrite_tag_urls(tag_text, depth));
        }
        remaining = &tag[end + 1..];
    }
    output.push_str(remaining);
    output
}

fn shell_inputs<'a>(
    shell: &'a str,
    preload: &'a [String],
    enabled: bool,
    depth: usize,
) -> (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, [String]>) {
    if !enabled {
        return (
            std::borrow::Cow::Borrowed(shell),
            std::borrow::Cow::Borrowed(preload),
        );
    }
    (
        std::borrow::Cow::Owned(rewrite_relative_shell_urls(shell, depth)),
        std::borrow::Cow::Owned(rewrite_relative_preloads(preload, depth)),
    )
}

#[async_trait::async_trait]
impl SsrAdapter for JsSsrAdapter {
    async fn render(&self, request: SsrHttpRequest, context: SsrContext) -> Result<SsrResponse> {
        let _render = self.render_lock.lock().await;
        let url = if context.url.is_empty() {
            request.uri.clone()
        } else {
            context.url.clone()
        };
        let asset_depth = context.asset_depth.unwrap_or_else(|| document_depth(&url));
        let environment = RuntimeEnvironment {
            ssr: true,
            request_id: None,
        };
        let graph = self.graph.clone().unwrap_or_else(|| CompiledModuleGraph {
            entry: self.module.id.clone(),
            modules: vec![self.module.clone()],
        });
        // Keep the legacy URL argument, adding a lossless request payload.
        // Bytes stay binary here rather than a lossy UTF-8 body conversion.
        let mut request_object = indexmap::IndexMap::new();
        request_object.insert("method".into(), JsValue::String(request.method.clone()));
        request_object.insert("uri".into(), JsValue::String(request.uri.clone()));
        request_object.insert(
            "headers".into(),
            JsValue::Array(
                request
                    .headers
                    .iter()
                    .map(|(name, value)| {
                        JsValue::Array(vec![
                            JsValue::String(name.clone()),
                            JsValue::String(value.clone()),
                        ])
                    })
                    .collect(),
            ),
        );
        request_object.insert("body".into(), JsValue::Bytes(request.body.clone()));
        let request_value = JsValue::Object(request_object);
        if self.streaming {
            let stream = self
                .runtime
                .invoke_module_graph_stream(
                    graph,
                    &self.export,
                    vec![JsValue::String(url), request_value],
                    environment,
                )
                .await?;
            let mut response = js_render_response(stream.head, &self.export)?;
            let (prefix, suffix) = if let Some(shell) = &self.shell {
                if shell.matches("<!--ssr-outlet-->").count() != 1 {
                    return Err(FerriteError::Ssr(
                        "streaming shell requires exactly one ssr-outlet".into(),
                    ));
                }
                let (shell, preload) = shell_inputs(
                    shell,
                    &context.preload,
                    self.relative_base_assets,
                    asset_depth,
                );
                let shell = inject_shell(&shell, "<!--ssr-outlet-->", &preload);
                let (prefix, suffix) = shell
                    .split_once("<!--ssr-outlet-->")
                    .expect("validated outlet");
                (
                    Some(bytes::Bytes::from(prefix.to_owned())),
                    Some(bytes::Bytes::from(suffix.to_owned())),
                )
            } else {
                (None, None)
            };
            response.body = crate::RenderBody::Stream(Box::pin(ShellStream {
                inner: Some(stream.body),
                prefix,
                suffix,
            }));
            return Ok(response);
        }
        let result = self
            .runtime
            .invoke_module_graph(
                graph,
                &self.export,
                vec![JsValue::String(url), request_value],
                environment,
            )
            .await?;
        let mut response = js_render_response(result, &self.export)?;
        if let (Some(shell), crate::RenderBody::Full(html)) = (&self.shell, &mut response.body) {
            let (shell, preload) = shell_inputs(
                shell,
                &context.preload,
                self.relative_base_assets,
                asset_depth,
            );
            *html = inject_shell(&shell, html, &preload);
        }
        Ok(response)
    }
}

/// Structured JavaScript rendering result. Streaming requires a separate
/// runtime contract and is deliberately not accepted as a JSON result.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JsRenderResponse {
    html: String,
    #[serde(default = "default_render_status")]
    status: f64,
    #[serde(default)]
    headers: Vec<(String, String)>,
}

fn default_render_status() -> f64 {
    200.0
}

fn js_render_response(value: JsValue, export: &str) -> Result<SsrResponse> {
    if let JsValue::String(html) = value {
        return Ok(SsrResponse::html(html));
    }
    let json = ferrite_runtime::js_value_to_json(&value)?;
    let rendered: JsRenderResponse = serde_json::from_value(json).map_err(|error| FerriteError::Ssr(format!(
        "`{export}` must return an HTML string or {{ html, status?, headers?: [[name, value], ...] }}: {error}"
    )))?;
    if !rendered.status.is_finite()
        || rendered.status.fract() != 0.0
        || !(200.0..=599.0).contains(&rendered.status)
    {
        return Err(FerriteError::Ssr(format!(
            "`{export}` returned invalid final HTTP status {} (expected 200..599)",
            rendered.status
        )));
    }
    let mut response = SsrResponse::html(rendered.html);
    response.status = rendered.status as u16;
    // Explicit Content-Type takes precedence over the HTML default.
    if rendered
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        response.headers.clear();
    }
    response.headers.extend(rendered.headers);
    Ok(response)
}

/// A loaded SSR module (`ssrLoadModule`, §22).
#[derive(Debug, Clone)]
pub struct SsrModule {
    /// Module id.
    pub id: String,
    /// Transformed SSR code.
    pub code: String,
    /// Transitive dependency ids.
    pub dependencies: Vec<String>,
}

/// Preserve shell ordering without buffering the renderer or emitting a suffix
/// after a failed stream. Dropping this wrapper drops the process-owned body.
struct ShellStream {
    inner: Option<futures::stream::BoxStream<'static, Result<Vec<u8>>>>,
    prefix: Option<bytes::Bytes>,
    suffix: Option<bytes::Bytes>,
}
impl futures::Stream for ShellStream {
    type Item = Result<bytes::Bytes>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        if let Some(prefix) = self.prefix.take() {
            return std::task::Poll::Ready(Some(Ok(prefix)));
        }
        if let Some(inner) = self.inner.as_mut() {
            match inner.as_mut().poll_next(cx) {
                std::task::Poll::Pending => return std::task::Poll::Pending,
                std::task::Poll::Ready(Some(Ok(bytes))) => {
                    return std::task::Poll::Ready(Some(Ok(bytes.into())))
                }
                std::task::Poll::Ready(Some(Err(error))) => {
                    self.inner = None;
                    self.suffix = None;
                    return std::task::Poll::Ready(Some(Err(error)));
                }
                std::task::Poll::Ready(None) => self.inner = None,
            }
        }
        std::task::Poll::Ready(self.suffix.take().map(Ok))
    }
}

#[cfg(all(test, feature = "rquickjs"))]
mod rquickjs_tests {
    use super::*;
    use ferrite_runtime::{CompiledModule, CompiledModuleGraph};

    #[tokio::test]
    async fn rquickjs_renders_compiled_graph() {
        let graph = CompiledModuleGraph {
            entry: "/entry.js".into(),
            modules: vec![
                CompiledModule {
                    id: "/entry.js".into(),
                    code: "import { label } from './dep.js'; export function render(url, request) { return { html: '<h1>' + label + ' ' + url + ' ' + request.method + '</h1>', status: 201, headers: [['x-engine','rquickjs']] }; }".into(),
                    url: None,
                },
                CompiledModule {
                    id: "/dep.js".into(),
                    code: "export const label = 'ssr';".into(),
                    url: None,
                },
            ],
        };
        let runtime: Arc<dyn JsRuntime> =
            Arc::new(ferrite_runtime::quickjs::QuickJsRuntime::with_defaults());
        let adapter = JsSsrAdapter::new_graph(runtime, graph).unwrap();
        let response = adapter
            .render(
                SsrHttpRequest {
                    method: "GET".into(),
                    uri: "/hello".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                },
                SsrContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(response.status, 201);
        assert!(
            matches!(&response.body, crate::RenderBody::Full(html) if html.contains("ssr /hello GET"))
        );
        assert!(response
            .headers
            .iter()
            .any(|(name, value)| name == "x-engine" && value == "rquickjs"));
    }

    #[tokio::test]
    async fn relative_base_shell_and_preloads_use_document_depth() {
        let graph = CompiledModuleGraph {
            entry: "/entry.js".into(),
            modules: vec![CompiledModule {
                id: "/entry.js".into(),
                code: "export function render() { return '<a href=\"./body\">body</a>'; }".into(),
                url: None,
            }],
        };
        let runtime: Arc<dyn JsRuntime> =
            Arc::new(ferrite_runtime::quickjs::QuickJsRuntime::with_defaults());
        let adapter = JsSsrAdapter::new_graph(runtime, graph)
            .unwrap()
            .with_shell("<head><base href=\"./\"></head><body><script src='./assets/app.js'></script><img src=./assets/icon.png><!--ssr-outlet--></body>")
            .with_relative_base_assets(true);
        let response = adapter
            .render(
                SsrHttpRequest {
                    method: "GET".into(),
                    uri: "/products/item".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                },
                SsrContext {
                    preload: vec!["./ssr-assets/assets/app.css".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let crate::RenderBody::Full(html) = response.body else {
            panic!("expected full body");
        };
        assert!(html.contains("src='../assets/app.js'"), "{html}");
        assert!(html.contains("src=../assets/icon.png"), "{html}");
        assert!(html.contains("<base href=\"./\">"), "{html}");
        assert!(
            html.contains("href=\"../ssr-assets/assets/app.css\""),
            "{html}"
        );
        assert!(html.contains("<a href=\"./body\">body</a>"), "{html}");
    }

    #[tokio::test]
    async fn rquickjs_streams_compiled_graph_with_shell() {
        use futures::StreamExt;
        let graph = CompiledModuleGraph {
            entry: "/entry.js".into(),
            modules: vec![CompiledModule {
                id: "/entry.js".into(),
                code: r#"export function render(url) {
                  let index = 0;
                  const chunks = ['<h1>', url, '</h1>'];
                  return {
                    status: 200,
                    headers: [],
                    body: new ReadableStream({
                      pull(controller) {
                        if (index < chunks.length) controller.enqueue(chunks[index++]);
                        else controller.close();
                      }
                    })
                  };
                }"#
                .into(),
                url: None,
            }],
        };
        let runtime: Arc<dyn JsRuntime> =
            Arc::new(ferrite_runtime::quickjs::QuickJsRuntime::with_defaults());
        let adapter = JsSsrAdapter::new_graph(runtime, graph)
            .unwrap()
            .with_streaming(true)
            .with_shell("<html><!--ssr-outlet--></html>");
        let response = adapter
            .render(
                SsrHttpRequest {
                    method: "GET".into(),
                    uri: "/stream".into(),
                    headers: Vec::new(),
                    body: Vec::new(),
                },
                SsrContext::default(),
            )
            .await
            .unwrap();
        let crate::RenderBody::Stream(stream) = response.body else {
            panic!("expected streamed body");
        };
        let bytes = stream
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(bytes, b"<html><h1>/stream</h1></html>");
    }
}
