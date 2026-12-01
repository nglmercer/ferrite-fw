//! QuickJS embedded backend implemented with `rquickjs`.
//!
//! This is the replacement execution engine for pure JavaScript SSR and
//! embedded compiler workloads. Native `.node` addons are intentionally not
//! supported by this backend.

use crate::{
    CompiledModuleGraph, JsHandle, JsRuntime, JsStreamResponse, JsValue, ModuleNamespace,
    RuntimeEnvironment,
};
use ferrite_core::{FerriteError, Result};
use rquickjs::function::Args;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{Array, Context, Function, IntoJs, Module, Object, Persistent, Runtime, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::OwnedSemaphorePermit;

type Reply<T> = tokio::sync::oneshot::Sender<std::result::Result<T, String>>;

#[derive(Clone)]
struct ExecutionControl {
    cancelled: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    deadline: Option<Instant>,
}

impl ExecutionControl {
    fn new(timeout_ms: u64, shutdown: Arc<AtomicBool>) -> Self {
        Self::with_deadline(
            (timeout_ms != 0).then(|| Instant::now() + Duration::from_millis(timeout_ms)),
            shutdown,
        )
    }

    fn with_deadline(deadline: Option<Instant>, shutdown: Arc<AtomicBool>) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            shutdown,
            deadline,
        }
    }

    fn interrupted(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
            || self.shutdown.load(Ordering::Relaxed)
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn error(&self) -> String {
        if self.cancelled.load(Ordering::Relaxed) || self.shutdown.load(Ordering::Relaxed) {
            "rquickjs request cancelled or worker shut down".into()
        } else {
            "rquickjs request deadline exceeded (including queue time)".into()
        }
    }
}

enum Job {
    Reset,
    EvalGraph {
        graph: CompiledModuleGraph,
        reply: Reply<serde_json::Value>,
    },
    InvokeGraph {
        graph: CompiledModuleGraph,
        export: String,
        args: Vec<JsValue>,
        reply: Reply<serde_json::Value>,
    },
    Call {
        handle: u64,
        args: Vec<JsValue>,
        interleave_timers: bool,
        reply: Reply<serde_json::Value>,
    },
}

impl Job {
    fn cancelled(&self) -> bool {
        match self {
            Self::Reset => false,
            Self::EvalGraph { reply, .. }
            | Self::InvokeGraph { reply, .. }
            | Self::Call { reply, .. } => reply.is_closed(),
        }
    }
}

fn js_value_bytes(value: &JsValue) -> usize {
    match value {
        JsValue::Undefined | JsValue::Null => 4,
        JsValue::Bool(_) => 1,
        JsValue::Number(_) => 8,
        JsValue::String(value) => value.len(),
        JsValue::Bytes(bytes) => bytes.len(),
        JsValue::Array(items) => items.iter().map(js_value_bytes).sum::<usize>() + 2,
        JsValue::Object(map) => {
            map.iter()
                .map(|(key, value)| key.len() + js_value_bytes(value) + 2)
                .sum::<usize>()
                + 2
        }
        JsValue::Handle(_) => 8,
    }
}

fn timer_delay_ms(delay: Option<f64>, minimum: f64) -> u64 {
    let maximum = 2_147_483_647.0;
    let delay = delay.unwrap_or(0.0);
    if delay.is_nan() || delay <= minimum {
        minimum as u64
    } else if delay.is_infinite() || delay >= maximum {
        maximum as u64
    } else {
        delay as u64
    }
}

fn next_interval_due(scheduled: Instant, period: u64, now: Instant) -> Instant {
    let period = Duration::from_millis(period);
    let next = scheduled + period;
    if next < now {
        now + period
    } else {
        next
    }
}

impl Job {
    fn payload_bytes(&self) -> usize {
        fn graph_bytes(graph: &CompiledModuleGraph) -> usize {
            graph.entry.len()
                + graph
                    .modules
                    .iter()
                    .map(|module| {
                        module.id.len()
                            + module.code.len()
                            + module.url.as_deref().unwrap_or("").len()
                    })
                    .sum::<usize>()
        }
        match self {
            Self::Reset => 0,
            Self::EvalGraph { graph, .. } => graph_bytes(graph),
            Self::InvokeGraph {
                graph,
                export,
                args,
                ..
            } => graph_bytes(graph) + export.len() + args.iter().map(js_value_bytes).sum::<usize>(),
            Self::Call { args, .. } => args.iter().map(js_value_bytes).sum::<usize>(),
        }
    }
}

struct Request {
    job: Job,
    control: ExecutionControl,
}

struct CancelGuard(Arc<AtomicBool>);
impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Options for the embedded QuickJS runtime.
#[derive(Debug, Clone)]
pub struct QuickJsOptions {
    /// End-to-end request timeout in milliseconds; zero means no timeout.
    pub request_timeout_ms: u64,
    /// Maximum queued requests.
    pub queue_capacity: usize,
    /// Maximum serialized request payload bytes; zero uses 8 MiB.
    pub max_request_bytes: usize,
}

impl Default for QuickJsOptions {
    fn default() -> Self {
        Self {
            request_timeout_ms: 5000,
            queue_capacity: 64,
            max_request_bytes: 8 * 1024 * 1024,
        }
    }
}

/// QuickJS [`JsRuntime`] backend.
#[derive(Clone)]
pub struct QuickJsRuntime {
    jobs: Arc<Mutex<Option<mpsc::SyncSender<Request>>>>,
    shutdown: Arc<AtomicBool>,
    timeout_ms: u64,
    max_request_bytes: usize,
    stream_workers: Arc<Mutex<Vec<Arc<StreamWorker>>>>,
    stream_worker_limit: usize,
}

struct StreamWorker {
    runtime: QuickJsRuntime,
    idle: Arc<tokio::sync::Semaphore>,
}

struct StreamWorkerLease {
    worker: Arc<StreamWorker>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for StreamWorkerLease {
    fn drop(&mut self) {
        self.worker.runtime.reset_worker();
    }
}

impl QuickJsRuntime {
    #[must_use]
    pub fn new(options: QuickJsOptions) -> Self {
        let capacity = if options.queue_capacity == 0 {
            64
        } else {
            options.queue_capacity
        };
        Self::new_inner(options, capacity)
    }

    fn new_inner(options: QuickJsOptions, stream_worker_limit: usize) -> Self {
        let capacity = if options.queue_capacity == 0 {
            64
        } else {
            options.queue_capacity
        };
        let (tx, rx) = mpsc::sync_channel::<Request>(capacity);
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = shutdown.clone();
        thread::Builder::new()
            .name("ferrite-rquickjs".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || worker_loop(rx, worker_shutdown))
            .expect("spawn rquickjs worker");
        Self {
            jobs: Arc::new(Mutex::new(Some(tx))),
            shutdown,
            timeout_ms: options.request_timeout_ms,
            max_request_bytes: if options.max_request_bytes == 0 {
                8 * 1024 * 1024
            } else {
                options.max_request_bytes
            },
            stream_workers: Arc::new(Mutex::new(Vec::new())),
            stream_worker_limit,
        }
    }

    fn reset_worker(&self) {
        if self.shutdown.load(Ordering::Relaxed) {
            return;
        }
        let control = ExecutionControl::new(self.timeout_ms, self.shutdown.clone());
        if let Some(sender) = self
            .jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            let _ = sender.try_send(Request {
                job: Job::Reset,
                control,
            });
        }
    }

    fn lease_stream_worker(&self) -> Result<StreamWorkerLease> {
        let mut workers = self
            .stream_workers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for worker in workers.iter() {
            if let Ok(permit) = worker.idle.clone().try_acquire_owned() {
                return Ok(StreamWorkerLease {
                    worker: worker.clone(),
                    _permit: permit,
                });
            }
        }
        if workers.len() >= self.stream_worker_limit {
            return Err(FerriteError::Runtime(format!(
                "rquickjs streaming capacity exhausted ({} concurrent streams); finish open responses or increase queue_capacity",
                self.stream_worker_limit
            )));
        }
        let worker = Arc::new(StreamWorker {
            runtime: QuickJsRuntime::new_inner(
                QuickJsOptions {
                    request_timeout_ms: self.timeout_ms,
                    queue_capacity: 2,
                    max_request_bytes: self.max_request_bytes,
                },
                0,
            ),
            idle: Arc::new(tokio::sync::Semaphore::new(1)),
        });
        let permit = worker
            .idle
            .clone()
            .try_acquire_owned()
            .expect("new stream worker permit");
        workers.push(worker.clone());
        Ok(StreamWorkerLease {
            worker,
            _permit: permit,
        })
    }

    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(QuickJsOptions::default())
    }

    /// Stop accepting requests and cooperatively interrupt active guest code.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
    }

    fn send(&self, job: Job) -> Result<CancelGuard> {
        if self.shutdown.load(Ordering::Relaxed) {
            return Err(FerriteError::Runtime("rquickjs worker shut down".into()));
        }
        let control = ExecutionControl::new(self.timeout_ms, self.shutdown.clone());
        self.send_with_control(job, control)
    }

    fn send_with_control(&self, job: Job, control: ExecutionControl) -> Result<CancelGuard> {
        if job.payload_bytes() > self.max_request_bytes {
            return Err(FerriteError::Runtime(format!(
                "rquickjs request payload exceeds {} bytes; reduce the graph/arguments or explicitly configure max_request_bytes",
                self.max_request_bytes
            )));
        }
        let guard = CancelGuard(control.cancelled.clone());
        self.jobs
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .ok_or_else(|| FerriteError::Runtime("rquickjs worker stopped".into()))?
            .try_send(Request { job, control })
            .map_err(|error| {
                FerriteError::Runtime(format!("rquickjs worker queue unavailable: {error}"))
            })?;
        Ok(guard)
    }

    async fn receive<T>(
        &self,
        rx: tokio::sync::oneshot::Receiver<std::result::Result<T, String>>,
    ) -> Result<T> {
        rx.await
            .map_err(|_| FerriteError::Runtime("rquickjs worker stopped".into()))?
            .map_err(FerriteError::Runtime)
    }

    async fn evaluate_module_graph_with_deadline(
        &self,
        graph: CompiledModuleGraph,
        deadline: Option<Instant>,
    ) -> Result<ModuleNamespace> {
        graph.validate()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let control = ExecutionControl::with_deadline(deadline, self.shutdown.clone());
        let _guard = self.send_with_control(Job::EvalGraph { graph, reply: tx }, control)?;
        let json = self.receive(rx).await?;
        namespace_from_json(&json)
    }

    async fn call_with_deadline(
        &self,
        handle: &JsHandle,
        args: Vec<JsValue>,
        deadline: Option<Instant>,
    ) -> Result<JsValue> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let control = ExecutionControl::with_deadline(deadline, self.shutdown.clone());
        let _guard = self.send_with_control(
            Job::Call {
                handle: handle.id,
                args,
                interleave_timers: true,
                reply: tx,
            },
            control,
        )?;
        Ok(JsValue::from(self.receive::<serde_json::Value>(rx).await?))
    }
}

#[async_trait::async_trait]
impl JsRuntime for QuickJsRuntime {
    fn name(&self) -> &'static str {
        "rquickjs"
    }

    async fn evaluate_module(
        &self,
        module: crate::CompiledModule,
        env: RuntimeEnvironment,
    ) -> Result<ModuleNamespace> {
        self.evaluate_module_graph(
            CompiledModuleGraph {
                entry: module.id.clone(),
                modules: vec![module],
            },
            env,
        )
        .await
    }

    async fn evaluate_module_graph(
        &self,
        graph: CompiledModuleGraph,
        _env: RuntimeEnvironment,
    ) -> Result<ModuleNamespace> {
        graph.validate()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _guard = self.send(Job::EvalGraph { graph, reply: tx })?;
        let json = self.receive(rx).await?;
        namespace_from_json(&json)
    }

    async fn invoke_module_graph(
        &self,
        graph: CompiledModuleGraph,
        export: &str,
        args: Vec<JsValue>,
        _env: RuntimeEnvironment,
    ) -> Result<JsValue> {
        graph.validate()?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _guard = self.send(Job::InvokeGraph {
            graph,
            export: export.into(),
            args,
            reply: tx,
        })?;
        Ok(JsValue::from(self.receive::<serde_json::Value>(rx).await?))
    }

    async fn invoke_module_graph_stream(
        &self,
        graph: CompiledModuleGraph,
        export: &str,
        args: Vec<JsValue>,
        _env: RuntimeEnvironment,
    ) -> Result<JsStreamResponse> {
        graph.validate()?;
        const WRAPPER_ID: &str = "/@ferrite/stream-session";
        if graph.modules.iter().any(|module| module.id == WRAPPER_ID) {
            return Err(FerriteError::Runtime(
                "reserved stream wrapper module identity".into(),
            ));
        }
        let mut graph = graph;
        let wrapper = include_str!("stream_wrapper.js")
            .replace(
                "__ENTRY__",
                &serde_json::to_string(&graph.entry)
                    .map_err(|error| FerriteError::Runtime(error.to_string()))?,
            )
            .replace(
                "__EXPORT__",
                &serde_json::to_string(export)
                    .map_err(|error| FerriteError::Runtime(error.to_string()))?,
            );
        graph.modules.push(crate::CompiledModule {
            id: WRAPPER_ID.into(),
            code: wrapper,
            url: None,
        });
        graph.entry = WRAPPER_ID.into();

        let payload = graph.entry.len()
            + graph
                .modules
                .iter()
                .map(|module| {
                    module.id.len() + module.code.len() + module.url.as_deref().unwrap_or("").len()
                })
                .sum::<usize>()
            + export.len()
            + args.iter().map(js_value_bytes).sum::<usize>();
        if payload > self.max_request_bytes {
            return Err(FerriteError::Runtime(format!(
                "rquickjs request payload exceeds {} bytes; reduce the graph/arguments or explicitly configure max_request_bytes",
                self.max_request_bytes
            )));
        }

        let request_timeout_ms = self.timeout_ms;
        let deadline = (request_timeout_ms != 0)
            .then(|| Instant::now() + Duration::from_millis(request_timeout_ms));
        // A stream leases one bounded pool worker so a later graph cannot
        // retire the context that its `next` handle still references. Workers
        // are reused after the response instead of creating one thread per stream.
        let lease = self.lease_stream_worker()?;
        let runtime = lease.worker.runtime.clone();
        let namespace = runtime
            .evaluate_module_graph_with_deadline(graph, deadline)
            .await?;
        let start = namespace.get_function("start")?.clone();
        let next = namespace.get_function("next")?.clone();
        let head = runtime.call_with_deadline(&start, args, deadline).await?;
        crate::js_value_to_json(&head)?;

        let body = futures::stream::try_unfold(
            (runtime, next, deadline, lease),
            move |(runtime, next, deadline, lease)| async move {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(FerriteError::Runtime(
                        "rquickjs stream deadline exceeded".into(),
                    ));
                }
                let value = runtime.call_with_deadline(&next, vec![], deadline).await?;
                let chunk = decode_stream_chunk(&value)?;
                if chunk.done {
                    Ok(None)
                } else {
                    Ok(Some((chunk.bytes, (runtime, next, deadline, lease))))
                }
            },
        );
        Ok(JsStreamResponse {
            head,
            body: Box::pin(body),
        })
    }

    async fn call(&self, handle: &JsHandle, args: Vec<JsValue>) -> Result<JsValue> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _guard = self.send(Job::Call {
            handle: handle.id,
            args,
            interleave_timers: false,
            reply: tx,
        })?;
        Ok(JsValue::from(self.receive::<serde_json::Value>(rx).await?))
    }
}

fn namespace_from_json(json: &serde_json::Value) -> Result<ModuleNamespace> {
    let mut namespace = ModuleNamespace::default();
    let object = json
        .as_object()
        .ok_or_else(|| FerriteError::Runtime("rquickjs malformed export record".into()))?;
    for (name, entry) in object {
        let value = match entry.get("handle").and_then(serde_json::Value::as_u64) {
            Some(id) => JsValue::Handle(JsHandle {
                id,
                label: Some(format!("function {name}")),
            }),
            None => entry
                .get("value")
                .cloned()
                .map(JsValue::from)
                .unwrap_or(JsValue::Undefined),
        };
        namespace.exports.insert(name.clone(), value);
    }
    Ok(namespace)
}

fn explain_error(
    ctx: &rquickjs::Ctx<'_>,
    error: rquickjs::Error,
    control: &ExecutionControl,
) -> String {
    let mut detail = if matches!(error, rquickjs::Error::Exception) {
        let exception = ctx.catch();
        if let Some(exception) = exception.as_exception() {
            let message = exception
                .message()
                .unwrap_or_else(|| "uncatchable exception".into());
            let stack = exception.stack().unwrap_or_default();
            if stack.is_empty() {
                message
            } else {
                format!("{message}\n{stack}")
            }
        } else {
            format!("uncatchable or non-error exception: {exception:?}")
        }
    } else {
        format!("{error:?}")
    };
    if control.interrupted() {
        detail.push_str(&format!("; {}", control.error()));
    }
    detail
}

struct StreamChunk {
    done: bool,
    bytes: Vec<u8>,
}

fn decode_stream_chunk(value: &JsValue) -> Result<StreamChunk> {
    let json = crate::js_value_to_json(value)?;
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct EncodedChunk {
        done: bool,
        hex: String,
        error: Option<String>,
    }
    let chunk: EncodedChunk = serde_json::from_value(json).map_err(|error| {
        FerriteError::Runtime(format!("rquickjs malformed stream chunk: {error}"))
    })?;
    if let Some(error) = chunk.error {
        return Err(FerriteError::Runtime(format!(
            "rquickjs stream failed: {error}"
        )));
    }
    const CHUNK_BYTES: usize = 64 * 1024;
    if chunk.hex.len() > CHUNK_BYTES * 2 || !chunk.hex.len().is_multiple_of(2) {
        return Err(FerriteError::Runtime(
            "rquickjs invalid encoded stream chunk length".into(),
        ));
    }
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(FerriteError::Runtime(
            "rquickjs invalid encoded stream byte".into(),
        )),
    };
    let bytes = chunk
        .hex
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Ok((digit(pair[0])? << 4) | digit(pair[1])?))
        .collect::<Result<Vec<_>>>()?;
    if chunk.done && !bytes.is_empty() {
        return Err(FerriteError::Runtime(
            "rquickjs invalid terminal stream chunk".into(),
        ));
    }
    Ok(StreamChunk {
        done: chunk.done,
        bytes,
    })
}

#[derive(serde::Serialize)]
struct GuestUrlParts {
    href: String,
    protocol: String,
    username: String,
    password: String,
    host: String,
    hostname: String,
    port: String,
    pathname: String,
    search: String,
    hash: String,
    origin: String,
    error: Option<String>,
}

fn guest_url_parts(url: url::Url) -> GuestUrlParts {
    let hostname = url.host_str().unwrap_or_default().to_string();
    let port = url.port().map(|port| port.to_string()).unwrap_or_default();
    let host = if port.is_empty() {
        hostname.clone()
    } else {
        format!("{hostname}:{port}")
    };
    GuestUrlParts {
        href: url.as_str().to_string(),
        protocol: format!("{}:", url.scheme()),
        username: url.username().to_string(),
        password: url.password().unwrap_or_default().to_string(),
        host,
        hostname,
        port,
        pathname: url.path().to_string(),
        search: url
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default(),
        hash: url
            .fragment()
            .map(|fragment| format!("#{fragment}"))
            .unwrap_or_default(),
        origin: url.origin().ascii_serialization(),
        error: None,
    }
}

fn guest_url_json(result: std::result::Result<url::Url, String>) -> String {
    let parts = match result {
        Ok(url) => guest_url_parts(url),
        Err(error) => GuestUrlParts {
            href: String::new(),
            protocol: String::new(),
            username: String::new(),
            password: String::new(),
            host: String::new(),
            hostname: String::new(),
            port: String::new(),
            pathname: String::new(),
            search: String::new(),
            hash: String::new(),
            origin: String::new(),
            error: Some(error),
        },
    };
    serde_json::to_string(&parts)
        .unwrap_or_else(|_| "{\"error\":\"url serialization failed\"}".into())
}

fn parse_guest_url(input: String, has_base: bool, base: String) -> String {
    let parsed = if has_base {
        url::Url::parse(&base)
            .map_err(|error| format!("invalid base URL: {error}"))
            .and_then(|base| {
                base.join(&input)
                    .map_err(|error| format!("invalid URL: {error}"))
            })
    } else {
        url::Url::parse(&input).map_err(|error| format!("invalid URL: {error}"))
    };
    guest_url_json(parsed)
}

fn parse_guest_port(value: &str) -> Option<Option<u16>> {
    if value.is_empty() {
        return Some(None);
    }
    if !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u16>().ok().map(Some)
}

fn split_guest_host_port(value: &str) -> Option<(&str, Option<Option<u16>>)> {
    if let Some(rest) = value.strip_prefix('[') {
        let end = rest.find(']')? + 1;
        let host = &value[..=end];
        let remainder = &value[end + 1..];
        if remainder.is_empty() {
            return Some((host, None));
        }
        let port = remainder.strip_prefix(':')?;
        if port.is_empty() {
            return Some((host, None));
        }
        return parse_guest_port(port).map(|port| (host, Some(port)));
    }
    if let Some(index) = value.rfind(':') {
        let host = &value[..index];
        let port = &value[index + 1..];
        if port.is_empty() {
            return Some((host, None));
        }
        return parse_guest_port(port).map(|port| (host, Some(port)));
    }
    Some((value, None))
}

fn mutate_guest_url(href: String, part: String, value: String) -> String {
    let parsed = url::Url::parse(&href).map_err(|error| format!("invalid URL: {error}"));
    let Ok(original) = parsed else {
        return guest_url_json(parsed);
    };
    let mut mutated = original.clone();
    let changed = (|| -> bool {
        match part.as_str() {
            "protocol" => {
                let scheme = value.strip_suffix(':').unwrap_or(&value);
                !scheme.is_empty() && mutated.set_scheme(scheme).is_ok()
            }
            "username" => mutated.set_username(&value).is_ok(),
            "password" => mutated
                .set_password((!value.is_empty()).then_some(value.as_str()))
                .is_ok(),
            "hostname" => {
                let bracketed = value.starts_with('[') && value.ends_with(']');
                if !bracketed && value.contains(':') {
                    false
                } else {
                    mutated.set_host(Some(&value)).is_ok()
                }
            }
            "host" => {
                let Some((host, port)) = split_guest_host_port(&value) else {
                    return false;
                };
                if host.is_empty() || mutated.set_host(Some(host)).is_err() {
                    return false;
                }
                match port {
                    Some(port) => mutated.set_port(port).is_ok(),
                    None => true,
                }
            }
            "port" => {
                let Some(port) = parse_guest_port(&value) else {
                    return false;
                };
                mutated.set_port(port).is_ok()
            }
            "pathname" => {
                mutated.set_path(&value);
                true
            }
            "search" => {
                let query = value.strip_prefix('?').unwrap_or(&value);
                mutated.set_query((!query.is_empty()).then_some(query));
                true
            }
            "hash" => {
                let fragment = value.strip_prefix('#').unwrap_or(&value);
                mutated.set_fragment((!fragment.is_empty()).then_some(fragment));
                true
            }
            _ => false,
        }
    })();
    guest_url_json(Ok(if changed { mutated } else { original }))
}

fn parse_guest_url_search(input: String) -> String {
    let input = input.strip_prefix('?').unwrap_or(&input);
    let pairs: Vec<(String, String)> = form_urlencoded::parse(input.as_bytes())
        .into_owned()
        .collect();
    serde_json::to_string(&pairs).unwrap_or_else(|_| "[]".into())
}

fn serialize_guest_url_search(pairs_json: String) -> String {
    let pairs: Vec<(String, String)> = serde_json::from_str(&pairs_json).unwrap_or_default();
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    for (name, value) in pairs {
        serializer.append_pair(&name, &value);
    }
    serializer.finish()
}

fn guest_random_hex(length: f64) -> String {
    if !length.is_finite() || length.fract() != 0.0 || length < 0.0 || length > 65536.0 {
        return String::new();
    }
    let length = length as usize;
    let mut bytes = vec![0u8; length];
    if getrandom::getrandom(&mut bytes).is_err() {
        return String::new();
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(length * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

struct GraphResolver;
impl Resolver for GraphResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &rquickjs::Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        if !name.starts_with('.') {
            return Ok(name.into());
        }
        let mut parts: Vec<&str> = base
            .rsplit_once('/')
            .map(|parts| parts.0)
            .unwrap_or("")
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        for part in name.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                part => parts.push(part),
            }
        }
        Ok(format!("/{}", parts.join("/")))
    }
}

struct GraphLoader(Arc<Mutex<HashMap<String, String>>>);
impl Loader for GraphLoader {
    fn load<'js>(
        &mut self,
        ctx: &rquickjs::Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, rquickjs::module::Declared>> {
        let code = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(name)
            .cloned()
            .ok_or_else(|| {
                rquickjs::Error::new_loading_message(name, "module missing from compiled graph")
            })?;
        Module::declare(ctx.clone(), name, code)
    }
}

struct TimerState {
    next_id: u64,
    timers: std::collections::BTreeMap<u64, Timer>,
    running: std::collections::BTreeSet<u64>,
    cleared: std::collections::BTreeSet<u64>,
}

struct Timer {
    due: Instant,
    callback: Persistent<rquickjs::Function<'static>>,
    interval: Option<u64>,
}

struct Engine {
    runtime: Runtime,
    context: Context,
    timers: Rc<RefCell<TimerState>>,
    handles: RefCell<HashMap<u64, Persistent<rquickjs::Function<'static>>>>,
    next_handle: Arc<AtomicU64>,
    active_control: Arc<Mutex<ExecutionControl>>,
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.handles.borrow_mut().clear();
        self.timers.borrow_mut().timers.clear();
    }
}

impl Engine {
    fn new(
        control: ExecutionControl,
        next_handle: Arc<AtomicU64>,
    ) -> std::result::Result<Self, String> {
        let runtime =
            Runtime::new().map_err(|error| format!("rquickjs runtime init: {error:?}"))?;
        runtime.set_max_stack_size(4 * 1024 * 1024);
        let active_control = Arc::new(Mutex::new(control));
        let interrupt_control = active_control.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            interrupt_control
                .lock()
                .map(|control| control.interrupted())
                .unwrap_or(true)
        })));
        let context =
            Context::full(&runtime).map_err(|error| format!("rquickjs context init: {error:?}"))?;
        let timers = Rc::new(RefCell::new(TimerState {
            next_id: 1,
            timers: std::collections::BTreeMap::new(),
            running: std::collections::BTreeSet::new(),
            cleared: std::collections::BTreeSet::new(),
        }));
        context
            .with(|ctx| {
                let set_timers = timers.clone();
                let set_timeout = Function::new(ctx.clone(), move |callback: Function, delay: Option<f64>| {
                    let mut timers = set_timers.borrow_mut();
                    let id = timers.next_id;
                    timers.next_id += 1;
                    let delay = timer_delay_ms(delay, 0.0);
                    let due = Instant::now() + Duration::from_millis(delay);
                    let callback_ctx = callback.ctx().clone();
                    let callback = Persistent::save(&callback_ctx, callback);
                    timers.timers.insert(id, Timer { due, callback, interval: None });
                    id
                })?;
                let set_interval_timers = timers.clone();
                let set_interval = Function::new(ctx.clone(), move |callback: Function, delay: Option<f64>| {
                    let mut timers = set_interval_timers.borrow_mut();
                    let id = timers.next_id;
                    timers.next_id += 1;
                    let delay = timer_delay_ms(delay, 1.0);
                    let due = Instant::now() + Duration::from_millis(delay);
                    let callback_ctx = callback.ctx().clone();
                    let callback = Persistent::save(&callback_ctx, callback);
                    timers.timers.insert(id, Timer { due, callback, interval: Some(delay) });
                    id
                })?;
                let clear_timers = timers.clone();
                let clear_timeout = Function::new(ctx.clone(), move |id: Option<f64>| {
                    if let Some(id) = id {
                        let id = id as u64;
                        let mut timers = clear_timers.borrow_mut();
                        timers.timers.remove(&id);
                        if timers.running.contains(&id) {
                            timers.cleared.insert(id);
                        }
                    }
                })?;
                ctx.globals().set("__ferriteSetTimeout", set_timeout)?;
                ctx.globals().set("__ferriteSetInterval", set_interval)?;
                ctx.globals().set("__ferriteClearTimeout", clear_timeout)?;
                let parse_url = Function::new(ctx.clone(), parse_guest_url)?;
                let mutate_url = Function::new(ctx.clone(), mutate_guest_url)?;
                let parse_url_search = Function::new(ctx.clone(), parse_guest_url_search)?;
                let serialize_url_search = Function::new(ctx.clone(), serialize_guest_url_search)?;
                ctx.globals().set("__ferriteParseUrl", parse_url)?;
                ctx.globals().set("__ferriteMutateUrl", mutate_url)?;
                ctx.globals().set("__ferriteParseUrlSearch", parse_url_search)?;
                ctx.globals().set("__ferriteSerializeUrlSearch", serialize_url_search)?;
                let random_hex = Function::new(ctx.clone(), guest_random_hex)?;
                ctx.globals().set("__ferriteRandomHex", random_hex)?;
                ctx.eval::<(), _>(
                    r#"
if (typeof console === 'undefined') globalThis.console = {log(){},info(){},warn(){},error(){},debug(){},trace(){}};
if (typeof setTimeout === 'undefined') {
  globalThis.setTimeout = function setTimeout(callback, delay, ...args) {
    if (typeof callback !== 'function') throw new TypeError('setTimeout callback must be a function');
    return globalThis.__ferriteSetTimeout(function ferriteTimer() { callback(...args); }, Number(delay));
  };
  globalThis.clearTimeout = function clearTimeout(id) { globalThis.__ferriteClearTimeout(id); };
  globalThis.setInterval = function setInterval(callback, delay, ...args) {
    if (typeof callback !== 'function') throw new TypeError('setInterval callback must be a function');
    return globalThis.__ferriteSetInterval(function ferriteInterval() { callback(...args); }, Number(delay));
  };
  globalThis.clearInterval = function clearInterval(id) { globalThis.__ferriteClearTimeout(id); };
}
if (typeof TextEncoder === 'undefined') {
  class FerriteTextEncoder {
    encode(input) {
      input = input === undefined ? '' : String(input);
      const bytes = [];
      for (let index = 0; index < input.length; index++) {
        let code = input.charCodeAt(index);
        if (code >= 0xd800 && code <= 0xdbff && index + 1 < input.length) {
          const next = input.charCodeAt(index + 1);
          if (next >= 0xdc00 && next <= 0xdfff) {
            code = 0x10000 + ((code - 0xd800) << 10) + next - 0xdc00;
            index++;
          } else {
            code = 0xfffd;
          }
        } else if (code >= 0xd800 && code <= 0xdfff) {
          code = 0xfffd;
        }
        if (code < 0x80) bytes.push(code);
        else if (code < 0x800) bytes.push(0xc0 | (code >> 6), 0x80 | (code & 63));
        else if (code < 0x10000) bytes.push(0xe0 | (code >> 12), 0x80 | ((code >> 6) & 63), 0x80 | (code & 63));
        else bytes.push(0xf0 | (code >> 18), 0x80 | ((code >> 12) & 63), 0x80 | ((code >> 6) & 63), 0x80 | (code & 63));
      }
      return new Uint8Array(bytes);
    }
    encodeInto(input, destination) {
      input = input === undefined ? '' : String(input);
      if (!(destination instanceof Uint8Array)) throw new TypeError('encodeInto destination must be a Uint8Array');
      let read = 0;
      let written = 0;
      while (read < input.length) {
        let code = input.charCodeAt(read);
        let units = 1;
        if (code >= 0xd800 && code <= 0xdbff && read + 1 < input.length) {
          const next = input.charCodeAt(read + 1);
          if (next >= 0xdc00 && next <= 0xdfff) {
            code = 0x10000 + ((code - 0xd800) << 10) + next - 0xdc00;
            units = 2;
          } else {
            code = 0xfffd;
          }
        } else if (code >= 0xd800 && code <= 0xdfff) {
          code = 0xfffd;
        }
        const bytes = [];
        if (code < 0x80) bytes.push(code);
        else if (code < 0x800) bytes.push(0xc0 | (code >> 6), 0x80 | (code & 63));
        else if (code < 0x10000) bytes.push(0xe0 | (code >> 12), 0x80 | ((code >> 6) & 63), 0x80 | (code & 63));
        else bytes.push(0xf0 | (code >> 18), 0x80 | ((code >> 12) & 63), 0x80 | ((code >> 6) & 63), 0x80 | (code & 63));
        if (written + bytes.length > destination.length) break;
        for (const byte of bytes) destination[written++] = byte;
        read += units;
      }
      return { read, written };
    }
  }
  globalThis.TextEncoder = FerriteTextEncoder;
}
if (typeof TextDecoder === 'undefined') {
  class FerriteTextDecoder {
    constructor(label = 'utf-8', options = {}) {
      const normalized = String(label).toLowerCase().trim();
      if (!['utf-8', 'utf8', 'unicode-1-1-utf-8'].includes(normalized)) throw new RangeError('unsupported text encoding');
      this.fatal = !!(options && options.fatal);
      this.ignoreBOM = !!(options && options.ignoreBOM);
      this.pending = [];
      this.bomChecked = false;
    }
    decode(input, options = {}) {
      const stream = !!(options && options.stream);
      const incoming = input === undefined
        ? []
        : Array.from(ArrayBuffer.isView(input)
          ? new Uint8Array(input.buffer, input.byteOffset, input.byteLength)
          : new Uint8Array(input));
      const bytes = this.pending.concat(incoming);
      this.pending = [];
      let output = '';
      let index = 0;
      if (!this.bomChecked) {
        if (bytes.length >= 3) {
          if (!this.ignoreBOM && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) index = 3;
          this.bomChecked = true;
        } else if (!stream || (bytes.length > 0 && (bytes[0] !== 0xef || (bytes.length === 2 && bytes[1] !== 0xbb)))) {
          this.bomChecked = true;
        }
      }
      const replacement = () => {
        if (this.fatal) throw new TypeError('invalid utf-8 input');
        output += '\ufffd';
      };
      while (index < bytes.length) {
        const first = bytes[index];
        if (first < 0x80) {
          output += String.fromCharCode(first);
          index++;
          continue;
        }
        let needed = 0;
        let code = 0;
        if (first >= 0xc2 && first <= 0xdf) {
          needed = 1; code = first & 31;
        } else if (first >= 0xe0 && first <= 0xef) {
          needed = 2; code = first & 15;
        } else if (first >= 0xf0 && first <= 0xf4) {
          needed = 3; code = first & 7;
        } else {
          replacement();
          index++;
          continue;
        }
        let continuationCount = 0;
        while (continuationCount < needed
          && index + continuationCount + 1 < bytes.length
          && (bytes[index + continuationCount + 1] & 0xc0) === 0x80) {
          continuationCount++;
        }
        if (continuationCount > 0) {
          const second = bytes[index + 1];
          const validSecond =
            (first !== 0xe0 || second >= 0xa0)
            && (first !== 0xed || second < 0xa0)
            && (first !== 0xf0 || second >= 0x90)
            && (first !== 0xf4 || second <= 0x8f);
          if (!validSecond) {
            replacement();
            index++;
            continue;
          }
        }
        if (continuationCount < needed) {
          if (stream && index + continuationCount + 1 >= bytes.length) {
            this.pending = bytes.slice(index);
            break;
          }
          replacement();
          index += continuationCount + 1;
          continue;
        }
        let value = code;
        for (let part = 1; part <= needed; part++) value = (value << 6) | (bytes[index + part] & 63);
        output += String.fromCodePoint(value);
        index += needed + 1;
      }
      if (!stream) {
        this.pending = [];
        this.bomChecked = false;
      }
      return output;
    }
  }
  globalThis.TextDecoder = FerriteTextDecoder;
}
if (typeof structuredClone === 'undefined') {
  globalThis.structuredClone = function structuredClone(value, seen = new Map()) {
    if (value === null || typeof value !== 'object') return value;
    if (seen.has(value)) return seen.get(value);
    if (value instanceof Date) { const clone = new Date(value.getTime()); seen.set(value, clone); return clone; }
    if (value instanceof RegExp) {
      const clone = new RegExp(value.source, value.flags);
      clone.lastIndex = value.lastIndex;
      seen.set(value, clone);
      return clone;
    }
    if (value instanceof Map) {
      const clone = new Map();
      seen.set(value, clone);
      for (const [key, entry] of value.entries()) clone.set(structuredClone(key, seen), structuredClone(entry, seen));
      return clone;
    }
    if (value instanceof Set) {
      const clone = new Set();
      seen.set(value, clone);
      for (const entry of value.values()) clone.add(structuredClone(entry, seen));
      return clone;
    }
    if (value instanceof ArrayBuffer) { const clone = value.slice(0); seen.set(value, clone); return clone; }
    if (ArrayBuffer.isView(value)) {
      const buffer = structuredClone(value.buffer, seen);
      const clone = value instanceof DataView
        ? new DataView(buffer, value.byteOffset, value.byteLength)
        : new value.constructor(buffer, value.byteOffset, value.length);
      seen.set(value, clone);
      return clone;
    }
    const clone = Array.isArray(value) ? [] : Object.create(Object.getPrototypeOf(value) || Object.prototype);
    seen.set(value, clone);
    for (const key of Object.keys(value)) clone[key] = structuredClone(value[key], seen);
    return clone;
  };
}

if (typeof URL === 'undefined') {
  function ferriteReadUrlParts(input, hasBase, base) {
    const parts = JSON.parse(globalThis.__ferriteParseUrl(input, hasBase, base));
    if (parts.error) throw new TypeError(parts.error);
    return parts;
  }
  function ferriteSearchPairs(input) {
    return JSON.parse(globalThis.__ferriteParseUrlSearch(input));
  }
  function ferriteSearchText(value) {
    const input = String(value);
    let output = '';
    for (let index = 0; index < input.length; index++) {
      const code = input.charCodeAt(index);
      if (code >= 0xd800 && code <= 0xdbff && index + 1 < input.length) {
        const next = input.charCodeAt(index + 1);
        if (next >= 0xdc00 && next <= 0xdfff) {
          output += input[index] + input[++index];
          continue;
        }
      }
      output += code >= 0xd800 && code <= 0xdfff ? '\ufffd' : input[index];
    }
    return output;
  }
  class FerriteURLSearchParams {
    constructor(init = '', owner = null) {
      this._owner = owner;
      this._pairs = [];
      if (init === undefined || init === null) return;
      if (init instanceof FerriteURLSearchParams) init = init.toString();
      if (typeof init === 'string') {
        this._replace(ferriteSearchText(init));
        return;
      }
      if (typeof init[Symbol.iterator] === 'function') {
        for (const entry of init) {
          const pair = Array.from(entry);
          if (pair.length !== 2) throw new TypeError('URLSearchParams entries must be name/value pairs');
          this._pairs.push([ferriteSearchText(pair[0]), ferriteSearchText(pair[1])]);
        }
      } else {
        for (const [name, value] of Object.entries(init)) {
          this._pairs.push([ferriteSearchText(name), ferriteSearchText(value)]);
        }
      }
      this._sync();
    }
    _replace(input) {
      this._pairs = ferriteSearchPairs(input);
    }
    _sync() {
      if (this._owner) this._owner._mutate('search', this.toString());
    }
    get size() { return this._pairs.length; }
    append(name, value) {
      this._pairs.push([ferriteSearchText(name), ferriteSearchText(value)]);
      this._sync();
    }
    delete(name, value) {
      name = String(name);
      const hasValue = arguments.length > 1;
      if (hasValue) value = String(value);
      this._pairs = this._pairs.filter((pair) => pair[0] !== name || (hasValue && pair[1] !== value));
      this._sync();
    }
    get(name) {
      name = String(name);
      const pair = this._pairs.find((entry) => entry[0] === name);
      return pair ? pair[1] : null;
    }
    getAll(name) {
      name = String(name);
      return this._pairs.filter((entry) => entry[0] === name).map((entry) => entry[1]);
    }
    has(name, value) {
      name = String(name);
      if (arguments.length > 1) {
        value = String(value);
        return this._pairs.some((pair) => pair[0] === name && pair[1] === value);
      }
      return this._pairs.some((pair) => pair[0] === name);
    }
    set(name, value) {
      name = ferriteSearchText(name);
      value = ferriteSearchText(value);
      const next = [];
      let written = false;
      for (const pair of this._pairs) {
        if (pair[0] !== name) next.push(pair);
        else if (!written) {
          next.push([name, value]);
          written = true;
        }
      }
      if (!written) next.push([name, value]);
      this._pairs = next;
      this._sync();
    }
    sort() {
      this._pairs = this._pairs
        .map((pair, index) => [pair, index])
        .sort((left, right) => left[0][0] < right[0][0] ? -1 : left[0][0] > right[0][0] ? 1 : left[1] - right[1])
        .map((entry) => entry[0]);
      this._sync();
    }
    toString() {
      return globalThis.__ferriteSerializeUrlSearch(JSON.stringify(this._pairs));
    }
    _iterator(kind) {
      const params = this;
      let index = 0;
      return {
        next() {
          if (index >= params._pairs.length) return {done: true, value: undefined};
          const pair = params._pairs[index++];
          const value = kind === 'entries' ? [pair[0], pair[1]] : kind === 'keys' ? pair[0] : pair[1];
          return {done: false, value};
        },
        [Symbol.iterator]() { return this; }
      };
    }
    entries() { return this._iterator('entries'); }
    keys() { return this._iterator('keys'); }
    values() { return this._iterator('values'); }
    forEach(callback, thisArg) {
      if (typeof callback !== 'function') throw new TypeError('URLSearchParams forEach callback must be a function');
      for (let index = 0; index < this._pairs.length; index++) {
        const pair = this._pairs[index];
        callback.call(thisArg, pair[1], pair[0], this);
      }
    }
    [Symbol.iterator]() { return this.entries(); }
  }
  class FerriteURL {
    constructor(input, base) {
      this._setParts(ferriteReadUrlParts(
        String(input),
        base !== undefined,
        base === undefined ? '' : String(base)
      ));
      Object.defineProperty(this, 'searchParams', {
        value: new FerriteURLSearchParams(this._parts.search, this),
        writable: false,
        enumerable: true,
        configurable: false
      });
    }
    _setParts(parts) {
      this._parts = parts;
      if (this.searchParams) this.searchParams._replace(parts.search);
    }
    _mutate(part, value) {
      const parts = JSON.parse(globalThis.__ferriteMutateUrl(this.href, part, String(value)));
      if (parts.error) throw new TypeError(parts.error);
      this._setParts(parts);
    }
    get href() { return this._parts.href; }
    set href(value) { this._setParts(ferriteReadUrlParts(String(value), false, '')); }
    get protocol() { return this._parts.protocol; }
    set protocol(value) { this._mutate('protocol', value); }
    get username() { return this._parts.username; }
    set username(value) { this._mutate('username', value); }
    get password() { return this._parts.password; }
    set password(value) { this._mutate('password', value); }
    get host() { return this._parts.host; }
    set host(value) { this._mutate('host', value); }
    get hostname() { return this._parts.hostname; }
    set hostname(value) { this._mutate('hostname', value); }
    get port() { return this._parts.port; }
    set port(value) { this._mutate('port', value); }
    get pathname() { return this._parts.pathname; }
    set pathname(value) { this._mutate('pathname', value); }
    get search() { return this._parts.search; }
    set search(value) { this._mutate('search', value); }
    get hash() { return this._parts.hash; }
    set hash(value) { this._mutate('hash', value); }
    get origin() { return this._parts.origin; }
    toString() { return this.href; }
    toJSON() { return this.href; }
    static canParse(input, base) {
      try {
        ferriteReadUrlParts(String(input), base !== undefined, base === undefined ? '' : String(base));
        return true;
      } catch {
        return false;
      }
    }
    static parse(input, base) {
      try {
        return new FerriteURL(input, base);
      } catch {
        return null;
      }
    }
  }
  globalThis.URLSearchParams = FerriteURLSearchParams;
  globalThis.URL = FerriteURL;
}

if (typeof crypto === 'undefined') globalThis.crypto = {};
if (typeof crypto.getRandomValues !== 'function') {
  crypto.getRandomValues = function getRandomValues(array) {
    if (!ArrayBuffer.isView(array) || array instanceof DataView || array instanceof Float32Array || array instanceof Float64Array || (typeof Float16Array !== 'undefined' && array instanceof Float16Array)) {
      throw new TypeError('crypto.getRandomValues requires an integer typed array');
    }
    const bytes = new Uint8Array(array.buffer, array.byteOffset, array.byteLength);
    if (bytes.length > 65536) {
      const error = new Error('crypto.getRandomValues byte length exceeds 65536');
      error.name = 'QuotaExceededError';
      throw error;
    }
    const hex = globalThis.__ferriteRandomHex(bytes.length);
    if (hex.length !== bytes.length * 2) throw new Error('secure randomness unavailable');
    for (let index = 0; index < bytes.length; index++) bytes[index] = parseInt(hex.slice(index * 2, index * 2 + 2), 16);
    return array;
  };
}
if (typeof crypto.randomUUID !== 'function') {
  crypto.randomUUID = function randomUUID() {
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const hex = Array.from(bytes, (byte) => byte.toString(16).padStart(2, '0'));
    return hex[0] + hex[1] + hex[2] + hex[3] + '-' + hex[4] + hex[5] + '-' + hex[6] + hex[7] + '-' + hex[8] + hex[9] + '-' + hex.slice(10).join('');
  };
}

if (typeof globalThis.__ferriteStreamBytes === 'undefined') {
  globalThis.__ferriteStreamBytes = function ferriteStreamBytes(value, offset) {
    let bytes;
    if (typeof value === 'string') bytes = new TextEncoder().encode(value);
    else if (ArrayBuffer.isView(value)) bytes = new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
    else if (value instanceof ArrayBuffer) bytes = new Uint8Array(value);
    else if (Array.isArray(value)) bytes = Uint8Array.from(value);
    else throw new TypeError('stream chunks must be strings, ArrayBuffers, typed arrays, or byte arrays');
    offset = Number(offset);
    if (!Number.isInteger(offset) || offset < 0 || offset > bytes.length) throw new RangeError('invalid stream byte offset');
    const end = Math.min(bytes.length, offset + 65536);
    let hex = '';
    for (let index = offset; index < end; index++) hex += bytes[index].toString(16).padStart(2, '0');
    return { hex, length: bytes.length };
  };
}
"#,
                )
            })
            .map_err(|error| format!("rquickjs host init: {error:?}"))?;
        Ok(Self {
            runtime,
            context,
            timers,
            handles: RefCell::new(HashMap::new()),
            next_handle,
            active_control,
        })
    }

    fn set_control(&self, control: ExecutionControl) {
        *self
            .active_control
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = control;
    }

    fn check_control(&self) -> std::result::Result<(), String> {
        let control = self
            .active_control
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (!control.interrupted())
            .then_some(())
            .ok_or_else(|| control.error())
    }

    fn eval_graph(
        &mut self,
        graph: &CompiledModuleGraph,
        control: ExecutionControl,
    ) -> std::result::Result<serde_json::Value, String> {
        self.set_control(control.clone());
        self.check_control()?;
        let modules: HashMap<_, _> = graph
            .modules
            .iter()
            .map(|module| (module.id.clone(), module.code.clone()))
            .collect();
        self.runtime
            .set_loader(GraphResolver, GraphLoader(Arc::new(Mutex::new(modules))));
        let entry = graph
            .modules
            .iter()
            .find(|module| module.id == graph.entry)
            .ok_or_else(|| format!("entry {} missing", graph.entry))?;
        self.context.with(|ctx| {
            let (module, promise) =
                Module::declare(ctx.clone(), entry.id.clone(), entry.code.clone())
                    .and_then(Module::eval)
                    .map_err(|error| {
                        format!(
                            "rquickjs graph entry `{}` evaluation failed: {}",
                            graph.entry,
                            explain_error(&ctx, error, &control)
                        )
                    })?;
            self.settle_value(ctx.clone(), promise.into_value(), &control, false)
                .map_err(|error| {
                    format!(
                        "rquickjs graph entry `{}` promise failed: {error}",
                        graph.entry
                    )
                })?;
            self.check_control()?;
            let namespace = module
                .namespace()
                .map_err(|error| format!("rquickjs namespace failed: {error:?}"))?;
            let mut out = serde_json::Map::new();
            for key in namespace.keys::<String>() {
                let key = key.map_err(|error| format!("rquickjs export key failed: {error:?}"))?;
                let value: Value = namespace
                    .get(key.as_str())
                    .map_err(|error| format!("rquickjs export `{key}` failed: {error:?}"))?;
                out.insert(key.clone(), self.export_json(&ctx, value));
            }
            Ok::<_, String>(serde_json::Value::Object(out))
        })
    }

    fn export_json<'js>(&self, ctx: &rquickjs::Ctx<'js>, value: Value<'js>) -> serde_json::Value {
        if value.is_function() {
            if let Ok(function) = Function::from_value(value.clone()) {
                let id = self.next_handle.fetch_add(1, Ordering::Relaxed) + 1;
                self.handles
                    .borrow_mut()
                    .insert(id, Persistent::save(ctx, function));
                return serde_json::json!({ "handle": id });
            }
        }
        serde_json::json!({ "value": self.json_value(&value, 0) })
    }

    fn json_value(&self, value: &Value<'_>, depth: usize) -> serde_json::Value {
        if depth > 64 {
            return serde_json::Value::Null;
        }
        if value.is_null() || value.is_undefined() {
            return serde_json::Value::Null;
        }
        if let Some(value) = value.as_bool() {
            return serde_json::Value::Bool(value);
        }
        if let Some(value) = value.as_number() {
            return serde_json::Number::from_f64(value)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null);
        }
        if value.is_string() {
            return value
                .clone()
                .into_string()
                .and_then(|value| value.to_string().ok())
                .map(serde_json::Value::String)
                .unwrap_or(serde_json::Value::Null);
        }
        if value.is_array() {
            if let Some(array) = value.clone().into_array() {
                let mut out = Vec::new();
                for index in 0..array.len() {
                    if let Ok(item) = array.get::<Value>(index) {
                        out.push(self.json_value(&item, depth + 1));
                    }
                }
                return serde_json::Value::Array(out);
            }
        }
        if value.is_object() {
            if let Some(object) = value.as_object() {
                let mut out = serde_json::Map::new();
                for key in object.keys::<String>().flatten() {
                    if let Ok(item) = object.get::<_, Value>(key.as_str()) {
                        if !item.is_undefined() {
                            out.insert(key, self.json_value(&item, depth + 1));
                        }
                    }
                }
                return serde_json::Value::Object(out);
            }
        }
        serde_json::Value::Null
    }

    fn drain_ready_work<'js>(
        &self,
        ctx: &rquickjs::Ctx<'js>,
        control: &ExecutionControl,
        interleave_timers: bool,
    ) -> std::result::Result<(), String> {
        let mut ran_intervals = std::collections::BTreeSet::new();
        loop {
            self.check_control()?;
            while ctx.execute_pending_job() {
                self.check_control()?;
            }
            let next = self
                .timers
                .borrow()
                .timers
                .iter()
                .filter(|(id, _)| !ran_intervals.contains(*id))
                .map(|(id, timer)| (*id, timer.due))
                .min_by_key(|(_, due)| *due);
            let Some((id, due)) = next else {
                return Ok(());
            };
            if due > Instant::now() {
                return Ok(());
            }
            let timer = self.timers.borrow_mut().timers.remove(&id).unwrap();
            self.timers.borrow_mut().running.insert(id);
            let callback_error = match timer.callback.clone().restore(ctx) {
                Err(error) => Some(format!("rquickjs timer restore failed: {error:?}")),
                Ok(callback) => {
                    let result: std::result::Result<Value, _> = callback.call(());
                    result.err().map(|error| {
                        format!(
                            "rquickjs timer failed: {}",
                            explain_error(ctx, error, control)
                        )
                    })
                }
            };
            let is_interval = timer.interval.is_some();
            let mut timers = self.timers.borrow_mut();
            timers.running.remove(&id);
            let cleared = timers.cleared.remove(&id);
            if callback_error.is_none() && !cleared {
                if let Some(period) = timer.interval {
                    timers.timers.insert(
                        id,
                        Timer {
                            due: next_interval_due(timer.due, period, Instant::now()),
                            callback: timer.callback,
                            interval: Some(period),
                        },
                    );
                }
            }
            drop(timers);
            if let Some(error) = callback_error {
                return Err(error);
            }
            if is_interval {
                ran_intervals.insert(id);
            }
            while ctx.execute_pending_job() {
                self.check_control()?;
            }
            // Streaming reads interleave one timer turn with chunk delivery.
            // Non-streaming invocation drains chained one-shot timers, matching
            // event-loop progress before a later render, without letting one
            // continuously due interval monopolize that invocation.
            if interleave_timers {
                return Ok(());
            }
        }
    }

    fn settle_value<'js>(
        &self,
        ctx: rquickjs::Ctx<'js>,
        value: Value<'js>,
        control: &ExecutionControl,
        interleave_timers: bool,
    ) -> std::result::Result<Value<'js>, String> {
        if !value.is_promise() {
            self.drain_ready_work(&ctx, control, interleave_timers)?;
            return Ok(value);
        }
        let promise = value.into_promise().unwrap();
        loop {
            self.check_control()?;
            self.drain_ready_work(&ctx, control, interleave_timers)?;
            if let Some(result) = promise.result::<Value>() {
                return result.map_err(|error| explain_error(&ctx, error, control));
            }
            let next = self
                .timers
                .borrow()
                .timers
                .iter()
                .map(|(_, timer)| timer.due)
                .min();
            let Some(due) = next else {
                return Err("rquickjs promise cannot settle: no pending jobs or timers".into());
            };
            let now = Instant::now();
            if due > now {
                let wait = (due - now).min(Duration::from_millis(2));
                thread::sleep(wait);
            }
        }
    }

    fn js_value<'js>(
        &self,
        ctx: &rquickjs::Ctx<'js>,
        value: &JsValue,
    ) -> rquickjs::Result<Value<'js>> {
        match value {
            JsValue::Undefined => Ok(Value::new_undefined(ctx.clone())),
            JsValue::Null => Ok(Value::new_null(ctx.clone())),
            JsValue::Bool(value) => (*value).into_js(ctx),
            JsValue::Number(value) => (*value).into_js(ctx),
            JsValue::String(value) => value.clone().into_js(ctx),
            JsValue::Array(items) => {
                let array = Array::new(ctx.clone())?;
                for (index, item) in items.iter().enumerate() {
                    array.set(index, self.js_value(ctx, item)?)?;
                }
                Ok(array.into_value())
            }
            JsValue::Object(map) => {
                let object = Object::new(ctx.clone())?;
                for (key, item) in map {
                    object.set(key, self.js_value(ctx, item)?)?;
                }
                Ok(object.into_value())
            }
            JsValue::Bytes(bytes) => {
                let array = Array::new(ctx.clone())?;
                for (index, byte) in bytes.iter().enumerate() {
                    array.set(index, *byte)?;
                }
                Ok(array.into_value())
            }
            JsValue::Handle(_) => Err(rquickjs::Error::Unknown),
        }
    }

    fn call(
        &mut self,
        handle: u64,
        args: &[JsValue],
        control: ExecutionControl,
        interleave_timers: bool,
    ) -> std::result::Result<serde_json::Value, String> {
        self.set_control(control.clone());
        self.check_control()?;
        self.context.with(|ctx| {
            let persistent = self.handles.borrow().get(&handle).cloned().ok_or_else(|| {
                format!("rquickjs function handle {handle} is retired or unknown")
            })?;
            let function = persistent
                .restore(&ctx)
                .map_err(|error| format!("rquickjs handle restore failed: {error:?}"))?;
            let mut call_args = Args::new(ctx.clone(), args.len());
            for arg in args {
                let value = self
                    .js_value(&ctx, arg)
                    .map_err(|error| format!("rquickjs argument conversion failed: {error:?}"))?;
                call_args
                    .push_arg(value)
                    .map_err(|error| format!("rquickjs argument passing failed: {error:?}"))?;
            }
            let result: Value = function.call_arg(call_args).map_err(|error| {
                format!(
                    "rquickjs call failed: {}",
                    explain_error(&ctx, error, &control)
                )
            })?;
            let result = self
                .settle_value(ctx.clone(), result, &control, interleave_timers)
                .map_err(|error| format!("rquickjs promise failed: {error}"))?;
            self.check_control()?;
            Ok(self.json_value(&result, 0))
        })
    }
}

fn worker_loop(rx: mpsc::Receiver<Request>, shutdown: Arc<AtomicBool>) {
    let mut engine: Option<Engine> = None;
    let next_handle = Arc::new(AtomicU64::new(0));
    for request in rx {
        let Request { job, control } = request;
        if job.cancelled() || control.interrupted() || shutdown.load(Ordering::Relaxed) {
            continue;
        }
        match job {
            Job::Reset => {
                engine = None;
            }
            Job::EvalGraph { graph, reply } => {
                let result =
                    Engine::new(control.clone(), next_handle.clone()).and_then(|mut next| {
                        let result = next.eval_graph(&graph, control.clone());
                        if result.is_ok() {
                            engine = Some(next);
                        } else {
                            engine = None;
                        }
                        result
                    });
                let _ = reply.send(result);
            }
            Job::InvokeGraph {
                graph,
                export,
                args,
                reply,
            } => {
                let result =
                    Engine::new(control.clone(), next_handle.clone()).and_then(|mut engine| {
                        let namespace = engine.eval_graph(&graph, control.clone())?;
                        let handle = namespace
                            .get(&export)
                            .and_then(|value| value.get("handle"))
                            .and_then(serde_json::Value::as_u64)
                            .ok_or_else(|| {
                                format!("entry `{}` has no function export `{export}`", graph.entry)
                            })?;
                        engine.call(handle, &args, control.clone(), false)
                    });
                let _ = reply.send(result);
            }
            Job::Call {
                handle,
                args,
                interleave_timers,
                reply,
            } => {
                let result = engine
                    .as_mut()
                    .ok_or_else(|| "rquickjs runtime state is unavailable".to_string())
                    .and_then(|engine| {
                        engine.call(handle, &args, control.clone(), interleave_timers)
                    });
                let _ = reply.send(result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CompiledModule, JsRuntime};

    #[test]
    fn quickjs_interval_schedule_preserves_cadence_without_repeating_missed_ticks() {
        let start = Instant::now();
        assert_eq!(
            next_interval_due(start, 10, start + Duration::from_millis(5)),
            start + Duration::from_millis(10)
        );
        assert_eq!(
            next_interval_due(start, 10, start + Duration::from_millis(10)),
            start + Duration::from_millis(10)
        );
        assert_eq!(
            next_interval_due(start, 10, start + Duration::from_millis(11)),
            start + Duration::from_millis(21)
        );
    }

    fn graph(code: &str) -> CompiledModuleGraph {
        CompiledModuleGraph {
            entry: "/entry.js".into(),
            modules: vec![
                CompiledModule {
                    id: "/entry.js".into(),
                    code: code.into(),
                    url: None,
                },
                CompiledModule {
                    id: "/dep.js".into(),
                    code: "export const value = 41;".into(),
                    url: None,
                },
            ],
        }
    }

    #[tokio::test]
    async fn quickjs_evaluates_graph_and_calls_export() {
        let runtime = QuickJsRuntime::with_defaults();
        let graph = graph(
            "import { value } from './dep.js'; export const answer = value + 1; export function render(name) { return 'hello ' + name; }",
        );
        let env = RuntimeEnvironment {
            ssr: true,
            request_id: None,
        };
        let namespace = runtime
            .evaluate_module_graph(graph.clone(), env.clone())
            .await
            .unwrap();
        assert!(matches!(namespace.get("answer"), Some(JsValue::Number(value)) if *value == 42.0));
        let result = runtime
            .call(
                namespace.get_function("render").unwrap(),
                vec![JsValue::String("ferrite".into())],
            )
            .await
            .unwrap();
        assert!(matches!(result, JsValue::String(value) if value == "hello ferrite"));
        let invoked = runtime
            .invoke_module_graph(graph, "render", vec![JsValue::String("atomic".into())], env)
            .await
            .unwrap();
        assert!(matches!(invoked, JsValue::String(value) if value == "hello atomic"));
    }

    #[tokio::test]
    async fn quickjs_structured_clone_handles_built_in_containers() {
        let runtime = QuickJsRuntime::with_defaults();
        let value = runtime
            .invoke_module_graph(
                graph(
                    r#"export function render() {
                      const sharedBuffer = new ArrayBuffer(8);
                      const first = new Uint8Array(sharedBuffer, 2, 2);
                      const second = new Uint8Array(sharedBuffer, 2, 2);
                      first[0] = 9;
                      const data = new DataView(sharedBuffer, 2, 2);
                      data.setUint8(1, 8);
                      const cyclic = {};
                      cyclic.self = cyclic;
                      const key = {key: true};
                      const cloned = structuredClone({
                        map: new Map([[key, cyclic]]),
                        set: new Set([2]),
                        first,
                        second,
                        data,
                        expression: /x+final/gi,
                        cyclic,
                      });
                      const clonedKey = cloned.map.keys().next().value;
                      return {
                        map: cloned.map instanceof Map && cloned.map.get(clonedKey) === cloned.cyclic,
                        key: clonedKey.key === true && clonedKey !== key,
                        set: cloned.set instanceof Set && cloned.set.has(2),
                        first: cloned.first instanceof Uint8Array && cloned.first[0] === 9,
                        data: cloned.data instanceof DataView && cloned.data.getUint8(1) === 8,
                        shared: cloned.first.buffer === cloned.second.buffer && cloned.first.buffer !== sharedBuffer,
                        expression: cloned.expression instanceof RegExp && cloned.expression.source === 'x+final' && cloned.expression.flags === 'gi',
                        cyclic: cloned.cyclic.self === cloned.cyclic,
                      };
                    }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let json = crate::js_value_to_json(&value).unwrap();
        for key in [
            "map",
            "set",
            "first",
            "data",
            "shared",
            "expression",
            "cyclic",
        ] {
            assert_eq!(json[key], true, "{key}: {json}");
        }
    }

    #[tokio::test]
    async fn quickjs_text_codecs_follow_web_encoding_semantics() {
        let runtime = QuickJsRuntime::with_defaults();
        let graph = graph(
            r#"export function render() {
              const encoder = new TextEncoder();
              const euro = Array.from(encoder.encode('€'));
              const lone = Array.from(encoder.encode('\ud800'));
              const astral = Array.from(encoder.encode('💩'));
              const destination = new Uint8Array(3);
              const fit = encoder.encodeInto('éabc', destination);
              const short = encoder.encodeInto('é', new Uint8Array(1));
              const decoded = new TextDecoder().decode(encoder.encode('héllo 💩'));
              const bom = new TextDecoder().decode(new Uint8Array([0xef, 0xbb, 0xbf, 65]));
              const keptBom = new TextDecoder('utf-8', {ignoreBOM: true}).decode(new Uint8Array([0xef, 0xbb, 0xbf, 65]));
              const invalid = new TextDecoder().decode(new Uint8Array([0xed, 0xa0, 0x80]));
              const truncated = new TextDecoder().decode(new Uint8Array([0xe2, 0x82]));
              const interrupted = new TextDecoder().decode(new Uint8Array([0xe2, 0x82, 65]));
              const streamer = new TextDecoder();
              const streamed = [
                streamer.decode(new Uint8Array([0xe2]), {stream: true}),
                streamer.decode(new Uint8Array([0x82]), {stream: true}),
                streamer.decode(new Uint8Array([0xac]), {stream: true}),
              ].join('|');
              const bomStreamer = new TextDecoder();
              const streamedBom = [
                bomStreamer.decode(new Uint8Array([0xef]), {stream: true}),
                bomStreamer.decode(new Uint8Array([0xbb]), {stream: true}),
                bomStreamer.decode(new Uint8Array([0xbf, 65]), {stream: true}),
              ].join('|');
              const reused = new TextDecoder();
              reused.decode(new Uint8Array([65]));
              const reusedBom = reused.decode(new Uint8Array([0xef, 0xbb, 0xbf, 65]));
              const flushing = new TextDecoder();
              flushing.decode(new Uint8Array([0xe2, 0x82]), {stream: true});
              const flushed = flushing.decode();
              let fatalIncomplete = false;
              try {
                const fatalStream = new TextDecoder('utf-8', {fatal: true});
                fatalStream.decode(new Uint8Array([0xe2]), {stream: true});
                fatalStream.decode();
              } catch (error) { fatalIncomplete = error instanceof TypeError; }
              let fatal = false;
              try { new TextDecoder('utf-8', {fatal: true}).decode(new Uint8Array([0xff])); }
              catch (error) { fatal = error instanceof TypeError; }
              return {
                euro, lone, astral, fitRead: fit.read, fitWritten: fit.written,
                shortRead: short.read, shortWritten: short.written,
                decoded, bom, keptBomLength: keptBom.length, keptBomCode: keptBom.charCodeAt(0),
                invalidLength: invalid.length, invalidCode: invalid.charCodeAt(0),
                truncated, interrupted, streamed, streamedBom, reusedBom, flushed, fatalIncomplete, fatal
              };
            }"#,
        );
        let value = runtime
            .invoke_module_graph(
                graph,
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let json = crate::js_value_to_json(&value).unwrap();
        assert_eq!(json["euro"], serde_json::json!([226.0, 130.0, 172.0]));
        assert_eq!(json["lone"], serde_json::json!([239.0, 191.0, 189.0]));
        assert_eq!(
            json["astral"],
            serde_json::json!([240.0, 159.0, 146.0, 169.0])
        );
        assert_eq!(json["fitRead"], 2.0);
        assert_eq!(json["fitWritten"], 3.0);
        assert_eq!(json["shortRead"], 0.0);
        assert_eq!(json["shortWritten"], 0.0);
        assert_eq!(json["decoded"], "héllo 💩");
        assert_eq!(json["bom"], "A");
        assert_eq!(json["keptBomLength"], 2.0);
        assert_eq!(json["keptBomCode"], 65279.0);
        assert_eq!(json["invalidLength"], 3.0);
        assert_eq!(json["invalidCode"], 65533.0);
        assert_eq!(json["truncated"], "�");
        assert_eq!(json["interrupted"], "�A");
        assert_eq!(json["streamed"], "||€");
        assert_eq!(json["streamedBom"], "||A");
        assert_eq!(json["reusedBom"], "A");
        assert_eq!(json["flushed"], "�");
        assert_eq!(json["fatalIncomplete"], true);
        assert_eq!(json["fatal"], true);
    }

    #[tokio::test]
    async fn quickjs_url_and_search_params_follow_web_semantics() {
        let runtime = QuickJsRuntime::with_defaults();
        let graph = graph(
            r#"export function render() {
              const url = new URL('../next?q=1#top', 'https://user:pass@example.com:8443/a/b/');
              const initial = {
                href: url.href,
                protocol: url.protocol,
                username: url.username,
                password: url.password,
                host: url.host,
                hostname: url.hostname,
                port: url.port,
                pathname: url.pathname,
                search: url.search,
                hash: url.hash,
                origin: url.origin,
                json: url.toJSON()
              };
              url.pathname = '/docs';
              url.search = '?x=hello world&x=2';
              url.hash = 'intro';
              const mutated = url.href;
              const params = new URLSearchParams('a=1&a=2&space=hello+world');
              const paramsInitial = {
                size: params.size,
                first: params.get('a'),
                all: params.getAll('a').join(','),
                space: params.get('space'),
                serializedBefore: params.toString()
              };
              params.append('b', 'x y');
              params.set('a', 'last');
              const serializedAfter = params.toString();
              const keys = Array.from(params.keys()).join(',');
              const entries = Array.from(params.entries()).map((entry) => entry.join(':')).join('|');
              const live = new URL('https://example.com/?a=1');
              live.searchParams.set('b', 'two words');
              const liveSerialized = live.href;
              live.search = '?c=3';
              const liveAfterReplace = {
                href: live.href,
                b: live.searchParams.get('b'),
                c: live.searchParams.get('c')
              };
              const hostUrl = new URL('https://example.com/base');
              hostUrl.host = 'example.org:8443';
              const hostWithPort = hostUrl.href;
              hostUrl.port = '';
              const hostWithoutPort = hostUrl.href;
              hostUrl.hostname = 'www.example.org';
              const hostNameOnly = hostUrl.href;
              const sequence = new URLSearchParams([['seq', 'yes']]).get('seq');
              const record = new URLSearchParams({record: 'yes'}).get('record');
              const loneParams = new URLSearchParams();
              loneParams.append('a', '1');
              loneParams.append('x', '\ud800');
              const loneSerialized = loneParams.toString();
              const colonHost = new URL('https://x.test:8443/');
              colonHost.host = 'new.example:';
              const colonHostPreserved = colonHost.href;
              colonHost.hostname = 'other.example:443';
              const colonHostnameIgnored = colonHost.href;
              const emptyHostFile = new URL('file://h/a');
              emptyHostFile.host = ':';
              const emptyHostFileIgnored = emptyHostFile.href;
              const emptyHostCustom = new URL('foo://h:9/a');
              emptyHostCustom.host = ':';
              const emptyHostCustomIgnored = emptyHostCustom.href;
              const iterative = new URLSearchParams('a=1');
              const keysIterator = iterative.keys();
              const firstIteratorKey = keysIterator.next().value;
              iterative.append('b', '2');
              const secondIteratorKey = keysIterator.next().value;
              const visited = [];
              iterative.forEach((value, key) => {
                visited.push(key);
                if (key === 'a') iterative.append('c', '3');
              });
              const canParseRelative = URL.canParse('../relative', 'https://example.com/base/');
              const canParseInvalid = URL.canParse('not absolute');
              return {
                initial, mutated, paramsInitial, serializedAfter, keys, entries,
                liveSerialized, liveAfterReplace, hostWithPort, hostWithoutPort, hostNameOnly,
                loneSerialized, colonHostPreserved, colonHostnameIgnored,
                emptyHostFileIgnored, emptyHostCustomIgnored,
                firstIteratorKey, secondIteratorKey, visited: visited.join(','),
                sequence, record, canParseRelative, canParseInvalid
              };
            }"#,
        );
        let value = runtime
            .invoke_module_graph(
                graph,
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let json = crate::js_value_to_json(&value).unwrap();
        assert_eq!(
            json["initial"]["href"],
            "https://user:pass@example.com:8443/a/next?q=1#top"
        );
        assert_eq!(json["initial"]["protocol"], "https:");
        assert_eq!(json["initial"]["username"], "user");
        assert_eq!(json["initial"]["password"], "pass");
        assert_eq!(json["initial"]["host"], "example.com:8443");
        assert_eq!(json["initial"]["hostname"], "example.com");
        assert_eq!(json["initial"]["port"], "8443");
        assert_eq!(json["initial"]["pathname"], "/a/next");
        assert_eq!(json["initial"]["search"], "?q=1");
        assert_eq!(json["initial"]["hash"], "#top");
        assert_eq!(json["initial"]["origin"], "https://example.com:8443");
        assert_eq!(json["initial"]["json"], json["initial"]["href"]);
        assert_eq!(
            json["mutated"],
            "https://user:pass@example.com:8443/docs?x=hello%20world&x=2#intro"
        );
        assert_eq!(json["paramsInitial"]["size"], 3.0);
        assert_eq!(json["paramsInitial"]["first"], "1");
        assert_eq!(json["paramsInitial"]["all"], "1,2");
        assert_eq!(json["paramsInitial"]["space"], "hello world");
        assert_eq!(json["serializedAfter"], "a=last&space=hello+world&b=x+y");
        assert_eq!(json["keys"], "a,space,b");
        assert_eq!(json["entries"], "a:last|space:hello world|b:x y");
        assert_eq!(
            json["liveSerialized"],
            "https://example.com/?a=1&b=two+words"
        );
        assert_eq!(json["liveAfterReplace"]["href"], "https://example.com/?c=3");
        assert_eq!(json["liveAfterReplace"]["b"], serde_json::Value::Null);
        assert_eq!(json["liveAfterReplace"]["c"], "3");
        assert_eq!(json["hostWithPort"], "https://example.org:8443/base");
        assert_eq!(json["hostWithoutPort"], "https://example.org/base");
        assert_eq!(json["hostNameOnly"], "https://www.example.org/base");
        assert_eq!(json["loneSerialized"], "a=1&x=%EF%BF%BD");
        assert_eq!(json["colonHostPreserved"], "https://new.example:8443/");
        assert_eq!(json["colonHostnameIgnored"], "https://new.example:8443/");
        assert_eq!(json["emptyHostFileIgnored"], "file://h/a");
        assert_eq!(json["emptyHostCustomIgnored"], "foo://h:9/a");
        assert_eq!(json["firstIteratorKey"], "a");
        assert_eq!(json["secondIteratorKey"], "b");
        assert_eq!(json["visited"], "a,b,c");
        assert_eq!(json["sequence"], "yes");
        assert_eq!(json["record"], "yes");
        assert_eq!(json["canParseRelative"], true);
        assert_eq!(json["canParseInvalid"], false);
    }

    #[tokio::test]
    async fn quickjs_crypto_random_values_and_uuid() {
        let runtime = QuickJsRuntime::with_defaults();
        let graph = graph(
            r#"export function render() {
              const bytes = new Uint8Array(32);
              const returned = crypto.getRandomValues(bytes);
              const nonzero = Array.from(bytes).some((byte) => byte !== 0);
              const first = crypto.randomUUID();
              const second = crypto.randomUUID();
              const valid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(first);
              const int16 = new Int16Array(4);
              crypto.getRandomValues(int16);
              const viewFilled = Array.from(new Uint8Array(int16.buffer)).some((byte) => byte !== 0);
              let quota = false;
              try { crypto.getRandomValues(new Uint8Array(65537)); }
              catch (error) { quota = error && error.name === 'QuotaExceededError'; }
              let subclassRejected = false;
              class CustomFloat extends Float32Array {}
              try { crypto.getRandomValues(new CustomFloat(1)); }
              catch (error) { subclassRejected = error instanceof TypeError; }
              let floatsRejected = false;
              try { crypto.getRandomValues(new Float32Array(1)); }
              catch (error) { floatsRejected = error instanceof TypeError; }
              return {
                sameObject: returned === bytes,
                nonzero,
                valid,
                distinct: first !== second,
                viewFilled,
                quota,
                floatsRejected,
                subclassRejected
              };
            }"#,
        );
        let value = runtime
            .invoke_module_graph(
                graph,
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let json = crate::js_value_to_json(&value).unwrap();
        for key in [
            "sameObject",
            "nonzero",
            "valid",
            "distinct",
            "viewFilled",
            "quota",
            "floatsRejected",
            "subclassRejected",
        ] {
            assert_eq!(json[key], true, "{key}: {json}");
        }
    }

    #[tokio::test]
    async fn quickjs_settles_promises_and_supports_many_args() {
        let runtime = QuickJsRuntime::with_defaults();
        let graph = graph(
            "export async function sum(a,b,c,d,e,f) { await Promise.resolve(); return [a,b,c,d,e,f].reduce((x,y)=>x+y,0); }",
        );
        let result = runtime
            .invoke_module_graph(
                graph,
                "sum",
                (1..=6).map(|value| JsValue::Number(value as f64)).collect(),
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(result, JsValue::Number(value) if value == 21.0));
    }

    #[tokio::test]
    async fn quickjs_retires_handles_across_replacement_graphs() {
        let runtime = QuickJsRuntime::with_defaults();
        let env = RuntimeEnvironment {
            ssr: true,
            request_id: None,
        };
        let first = runtime
            .evaluate_module_graph(
                graph("export function render() { return 'first'; }"),
                env.clone(),
            )
            .await
            .unwrap();
        let old = first.get_function("render").unwrap().clone();
        runtime
            .evaluate_module_graph(graph("export function render() { return 'second'; }"), env)
            .await
            .unwrap();
        assert!(runtime.call(&old, vec![]).await.is_err());
    }

    #[tokio::test]
    async fn quickjs_streams_renderer_body_chunks() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::with_defaults();
        let graph = graph(
            r#"export async function render(url) {
              let index = 0;
              const chunks = ['<h1>', url, '</h1>'];
              return {
                status: 202,
                headers: [['x-stream', 'yes']],
                body: new ReadableStream({
                  pull(controller) {
                    if (index < chunks.length) controller.enqueue(chunks[index++]);
                    else controller.close();
                  }
                })
              };
            }"#,
        );
        let response = runtime
            .invoke_module_graph_stream(
                graph,
                "render",
                vec![JsValue::String("/stream".into())],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let head = crate::js_value_to_json(&response.head).unwrap();
        assert_eq!(head["status"], 202.0);
        let chunks = response.body.collect::<Vec<_>>().await;
        let body = chunks
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(body, b"<h1>/stream</h1>");
    }

    #[tokio::test]
    async fn quickjs_stream_supports_async_iteration_and_cancel() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::with_defaults();
        let response = runtime
            .invoke_module_graph_stream(
                graph(
                    r#"export async function render() {
                      const iterated = new ReadableStream({
                        start(controller) {
                          controller.enqueue('a');
                          controller.enqueue('b');
                          controller.close();
                        }
                      });
                      let collected = '';
                      for await (const chunk of iterated) collected += chunk;
                      let cancelled = 'no';
                      const cancellable = new ReadableStream({
                        start(controller) { controller.enqueue('ignored'); },
                        cancel(reason) { cancelled = reason; }
                      });
                      await cancellable.cancel('stopped');
                      return new ReadableStream({
                        start(controller) {
                          controller.enqueue(collected + ':' + cancelled);
                          controller.close();
                        }
                      });
                    }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let chunks = response.body.collect::<Vec<_>>().await;
        let body = chunks
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(body, b"ab:stopped");
    }

    #[tokio::test]
    async fn quickjs_stream_cancel_handles_early_exit_and_terminal_state() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::with_defaults();
        let response = runtime
            .invoke_module_graph_stream(
                graph(
                    r#"export async function render() {
                      let earlyCancel = 'none';
                      const looping = new ReadableStream({
                        pull(controller) { controller.enqueue('x'); },
                        cancel() { earlyCancel = 'called'; }
                      });
                      for await (const chunk of looping) break;

                      const late = new ReadableStream({
                        start(controller) {
                          setTimeout(() => {
                            controller.enqueue('late');
                            controller.close();
                          }, 0);
                        }
                      });
                      await late.cancel('early');
                      const lateRead = await late.getReader().read();

                      let cancelCount = 0;
                      const twice = new ReadableStream({cancel() { cancelCount++; }});
                      await twice.cancel('one');
                      await twice.cancel('two');

                      const failed = new ReadableStream({
                        start(controller) { controller.error(new Error('boom')); }
                      });
                      await new Promise(resolve => setTimeout(resolve, 0));
                      let failureCancel = 'none';
                      try { await failed.cancel(); }
                      catch (error) { failureCancel = error.message; }

                      return new ReadableStream({
                        start(controller) {
                          controller.enqueue([earlyCancel, String(lateRead.done), String(cancelCount), failureCancel].join(':'));
                          controller.close();
                        }
                      });
                    }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let chunks = response.body.collect::<Vec<_>>().await;
        let body = chunks
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(body, b"called:true:1:boom");
    }

    #[tokio::test]
    async fn quickjs_stream_fast_producer_is_not_aborted_by_queue_bound() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::with_defaults();
        let response = runtime
            .invoke_module_graph_stream(
                graph(
                    r#"export function render() {
                  return new ReadableStream({
                    start(controller) {
                      for (let index = 0; index < 32; index++) controller.enqueue(new Uint8Array(65536));
                      controller.close();
                    }
                  });
                }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment { ssr: true, request_id: None },
            )
            .await
            .unwrap();
        let chunks = response.body.collect::<Vec<_>>().await;
        let bytes = chunks
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert_eq!(bytes.len(), 32 * 65536);
    }

    #[tokio::test]
    async fn quickjs_stream_timers_close_even_while_chunks_are_ready() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::new(QuickJsOptions {
            request_timeout_ms: 500,
            ..Default::default()
        });
        let response = runtime
            .invoke_module_graph_stream(
                graph(
                    r#"export function render() {
                  return new ReadableStream({
                    start(controller) { setTimeout(() => controller.close(), 10); },
                    pull(controller) { for (let index = 0; index < 10; index++) controller.enqueue('x'); }
                  });
                }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment { ssr: true, request_id: None },
            )
            .await
            .unwrap();
        let chunks = response.body.collect::<Vec<_>>().await;
        let bytes = chunks
            .into_iter()
            .collect::<Result<Vec<_>>>()
            .unwrap()
            .concat();
        assert!(!bytes.is_empty());
    }

    #[tokio::test]
    async fn quickjs_stream_zero_timer_chain_does_not_block_ready_chunks() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::new(QuickJsOptions {
            request_timeout_ms: 200,
            ..Default::default()
        });
        let response = runtime
            .invoke_module_graph_stream(
                graph(
                    r#"export function render() {
                  return new ReadableStream({
                    start(controller) {
                      controller.enqueue('ready');
                      function chain() { setTimeout(chain, 0); }
                      chain();
                    }
                  });
                }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let mut body = response.body;
        assert_eq!(body.next().await.unwrap().unwrap(), b"ready");
    }

    #[tokio::test]
    async fn quickjs_nonstream_waits_for_chained_initialization_timers() {
        let runtime = QuickJsRuntime::with_defaults();
        let result = runtime
            .invoke_module_graph(
                graph(
                    r#"let initialized = false;
                  setTimeout(() => setTimeout(() => { initialized = true; }, 0), 0);
                  export function render() { return initialized ? 'ready' : 'uninitialized'; }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(result, JsValue::String(value) if value == "ready"));
    }

    #[tokio::test]
    async fn quickjs_intervals_repeat_and_support_cancellation() {
        let runtime = QuickJsRuntime::with_defaults();
        let result = runtime
            .invoke_module_graph(
                graph(
                    r#"export async function render() {
                  return await new Promise((resolve, reject) => {
                    let count = 0;
                    const id = setInterval(() => {
                      count += 1;
                      if (count === 3) { clearInterval(id); resolve(count); }
                    }, "1");
                    setTimeout(() => reject(new Error('interval did not repeat')), 100);
                  });
                }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(result, JsValue::Number(value) if value == 3.0));
    }

    #[tokio::test]
    async fn quickjs_timeout_interrupts_guest_loop() {
        let runtime = QuickJsRuntime::new(QuickJsOptions {
            request_timeout_ms: 50,
            ..Default::default()
        });
        let error = runtime
            .invoke_module_graph(
                graph("export function render() { while (true) {} }"),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("deadline") || error.to_string().contains("interrupted"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn quickjs_timeout_zero_timers_settle_renderer_promises() {
        let runtime = QuickJsRuntime::with_defaults();
        let result = runtime
            .invoke_module_graph(
                graph("export async function render() { return await new Promise(resolve => setTimeout(() => resolve('timer-ok'), 0)); }"),
                "render",
                vec![],
                RuntimeEnvironment { ssr: true, request_id: None },
            )
            .await
            .unwrap();
        assert!(matches!(result, JsValue::String(value) if value == "timer-ok"));
    }

    #[tokio::test]
    async fn quickjs_concurrent_streams_do_not_retire_each_other() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::with_defaults();
        let env = RuntimeEnvironment {
            ssr: true,
            request_id: None,
        };
        let source = r#"export function render(url) {
          let index = 0;
          const chunks = ['<' + url + '>', '</' + url + '>'];
          return new ReadableStream({pull(controller) {
            if (index < chunks.length) controller.enqueue(chunks[index++]);
            else controller.close();
          }});
        }"#;
        let mut first = runtime
            .invoke_module_graph_stream(
                graph(source),
                "render",
                vec![JsValue::String("one".into())],
                env.clone(),
            )
            .await
            .unwrap();
        assert_eq!(first.body.next().await.unwrap().unwrap(), b"<one>");
        let mut second = runtime
            .invoke_module_graph_stream(
                graph(source),
                "render",
                vec![JsValue::String("two".into())],
                env,
            )
            .await
            .unwrap();
        assert_eq!(second.body.next().await.unwrap().unwrap(), b"<two>");
        assert_eq!(first.body.next().await.unwrap().unwrap(), b"</one>");
        assert_eq!(second.body.next().await.unwrap().unwrap(), b"</two>");
        assert!(first.body.next().await.is_none());
        assert!(second.body.next().await.is_none());
    }

    #[tokio::test]
    async fn quickjs_stream_deadline_covers_all_body_reads() {
        use futures::StreamExt;
        let runtime = QuickJsRuntime::new(QuickJsOptions {
            request_timeout_ms: 50,
            ..Default::default()
        });
        let response = runtime
            .invoke_module_graph_stream(
                graph(
                    r#"export function render() {
                  return new ReadableStream({
                    start(controller) { controller.enqueue('first'); },
                    pull() { while (true) {} }
                  });
                }"#,
                ),
                "render",
                vec![],
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await
            .unwrap();
        let chunks = response.body.collect::<Vec<_>>().await;
        assert_eq!(chunks[0].as_ref().unwrap(), b"first");
        let error = chunks[1].as_ref().unwrap_err().to_string();
        assert!(
            error.contains("deadline") || error.contains("interrupted"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn quickjs_omits_undefined_object_properties() {
        let runtime = QuickJsRuntime::with_defaults();
        let result = runtime
            .invoke_module_graph(
                graph("export function render() { return {html:'ok',status:undefined,headers:undefined}; }"),
                "render",
                vec![],
                RuntimeEnvironment { ssr: true, request_id: None },
            )
            .await
            .unwrap();
        let JsValue::Object(object) = result else {
            panic!("expected object")
        };
        assert!(object.contains_key("html"));
        assert!(!object.contains_key("status"));
        assert!(!object.contains_key("headers"));
    }

    #[tokio::test]
    async fn quickjs_stream_payload_limit_is_combined() {
        let graph = graph(&format!(
            "export function render() {{ return '{}'; }}",
            "g".repeat(900)
        ));
        let args = vec![JsValue::String("a".repeat(700))];
        let runtime = QuickJsRuntime::new(QuickJsOptions {
            max_request_bytes: 1400,
            ..Default::default()
        });
        let result = runtime
            .invoke_module_graph_stream(
                graph,
                "render",
                args,
                RuntimeEnvironment {
                    ssr: true,
                    request_id: None,
                },
            )
            .await;
        let error = match result {
            Ok(_) => panic!("combined streaming payload must fail"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("payload exceeds"), "{error}");
    }

    #[test]
    fn quickjs_counts_binary_payload_bytes_exactly() {
        assert_eq!(js_value_bytes(&JsValue::Bytes(vec![0; 1024])), 1024);
    }

    #[tokio::test]
    async fn quickjs_stream_workers_are_bounded_and_reused() {
        let runtime = QuickJsRuntime::new(QuickJsOptions {
            queue_capacity: 1,
            ..Default::default()
        });
        let open = |runtime: QuickJsRuntime| async move {
            runtime
                .invoke_module_graph_stream(
                    graph("export function render() { return new ReadableStream({start(c){c.enqueue('x')}}); }"),
                    "render",
                    vec![],
                    RuntimeEnvironment { ssr: true, request_id: None },
                )
                .await
        };
        let first = open(runtime.clone()).await.unwrap();
        let error = match open(runtime.clone()).await {
            Ok(_) => panic!("second stream must respect the configured capacity"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("streaming capacity exhausted"),
            "{error}"
        );
        drop(first);
        open(runtime).await.unwrap();
    }

    #[tokio::test]
    async fn quickjs_timers_wait_wall_clock_and_support_cancellation() {
        let runtime = QuickJsRuntime::with_defaults();
        let started = Instant::now();
        let result = runtime
            .invoke_module_graph(
                graph("export async function render() { return await new Promise(resolve => setTimeout(() => resolve('delayed'), 25)); }"),
                "render",
                vec![],
                RuntimeEnvironment { ssr: true, request_id: None },
            )
            .await
            .unwrap();
        assert!(matches!(result, JsValue::String(value) if value == "delayed"));
        assert!(
            started.elapsed() >= Duration::from_millis(25),
            "{:?}",
            started.elapsed()
        );
        let result = runtime
            .invoke_module_graph(
                graph("export async function render() { const id = setTimeout(() => {}, 0); clearTimeout(id); return 'cancelled'; }"),
                "render",
                vec![],
                RuntimeEnvironment { ssr: true, request_id: None },
            )
            .await;
        assert!(result.is_ok());
    }
}
