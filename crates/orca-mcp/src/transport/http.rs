//! The HTTP transports: streamable HTTP, whose responses come as JSON or as
//! an event stream, and the SSE transport, which tries streamable HTTP first
//! and falls back to the legacy SSE transport.

use std::io::Read;
use std::sync::mpsc;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{ACCEPT, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use orca_core::capability::CapabilityReceipt;
use orca_core::mcp_types::McpServerConfig;

use crate::auth::{AuthAttempt, RemoteAuth, is_auth_required};
use crate::legacy_sse::LegacySseTransport;
use crate::sse::{SseDecoder, SseEvent};

use super::*;

pub(crate) const MAX_SSE_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// A streamable HTTP POST accepts both ways a server may answer it.
pub(crate) const HTTP_ACCEPT: &str = "application/json, text/event-stream";

static NEXT_SESSION_GENERATION: AtomicU64 = AtomicU64::new(1);

const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";

const MCP_PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";

/// How long the DELETE that ends a dropped transport's session may take.
const HTTP_SESSION_END_TIMEOUT: Duration = Duration::from_secs(2);

struct SseElicitationEnvelope {
    request: Value,
    response: tokio::sync::oneshot::Sender<Value>,
}

struct SseRequestContext {
    endpoint: String,
    /// Every header the request carries: configured, protocol, and session.
    headers: HeaderMap,
    id: u64,
    method: String,
    timeout: Duration,
}

struct SseAsyncRequest {
    client: reqwest::Client,
    context: SseRequestContext,
    params: Value,
    cancel: Arc<AtomicBool>,
    elicitation_sender: mpsc::Sender<SseElicitationEnvelope>,
}

/// Talks to a remote MCP server over streamable HTTP: each message is a POST
/// to one endpoint, and the server answers with JSON or an SSE stream.
pub(super) struct StreamableHttpTransport {
    server_name: String,
    endpoint: String,
    /// The configured headers, checked once when the transport is created.
    headers: HeaderMap,
    auth: Arc<RemoteAuth>,
    session: Mutex<HttpSession>,
    session_generation: AtomicU64,
    next_id: Mutex<u64>,
    client: reqwest::blocking::Client,
    startup_timeout: Duration,
    tool_timeout: Duration,
}

/// What `initialize` agreed with the server.
#[derive(Clone, Default)]
struct HttpSession {
    /// The `Mcp-Session-Id` the server assigned, when it uses sessions.
    id: Option<HeaderValue>,
    /// The protocol version the server answered with.
    protocol_version: Option<&'static str>,
}

/// Why a streamable HTTP request failed.
#[derive(Debug)]
enum HttpRequestError {
    /// The server answered with an error status, which `message` names, as
    /// in "failed with 405 Method Not Allowed".
    Status {
        status: StatusCode,
        /// Whether the request carried an `Mcp-Session-Id`.
        in_session: bool,
        message: String,
    },
    /// Any other failure, already worded for the user.
    Failed(String),
}

impl HttpRequestError {
    fn status(context: &SseRequestContext, status: StatusCode) -> Self {
        Self::Status {
            status,
            in_session: context.headers.contains_key(MCP_SESSION_ID_HEADER),
            message: format!("MCP SSE request '{}' failed with {status}", context.method),
        }
    }

    /// Whether the server turned the request's credentials away.
    fn unauthorized(&self) -> bool {
        matches!(self, Self::Status { status, .. } if *status == StatusCode::UNAUTHORIZED)
    }

    /// Whether the server has ended the session the request carried: it
    /// answers 404 to a session ID it no longer knows.
    fn ended_session(&self) -> bool {
        matches!(
            self,
            Self::Status { status, in_session: true, .. } if *status == StatusCode::NOT_FOUND
        )
    }

    fn into_message(self) -> String {
        match self {
            Self::Status { message, .. } | Self::Failed(message) => message,
        }
    }
}

impl From<String> for HttpRequestError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// The url a remote server is reached at.
pub(crate) fn remote_url(config: &McpServerConfig) -> Result<String, String> {
    config
        .url
        .clone()
        .ok_or_else(|| format!("MCP SSE server '{}' is missing url", config.name))
}

/// The headers a remote server is configured with, checked. A configured
/// session or protocol version header is left out: those are the
/// transport's to send, and a new session must start without either.
pub(crate) fn configured_headers(config: &McpServerConfig) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    for (name, value) in &config.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            format!(
                "MCP server '{}' has an invalid header name '{name}'",
                config.name
            )
        })?;
        let header_value = HeaderValue::from_str(value).map_err(|_| {
            format!(
                "MCP server '{}' has an invalid value for header '{name}'",
                config.name
            )
        })?;
        headers.append(header_name, header_value);
    }
    headers.remove(MCP_SESSION_ID_HEADER);
    headers.remove(MCP_PROTOCOL_VERSION_HEADER);
    Ok(headers)
}

impl StreamableHttpTransport {
    pub(super) fn new(config: &McpServerConfig, auth: Arc<RemoteAuth>) -> Result<Self, String> {
        Ok(Self {
            server_name: config.name.clone(),
            endpoint: remote_url(config)?,
            headers: configured_headers(config)?,
            auth,
            session: Mutex::new(HttpSession::default()),
            session_generation: AtomicU64::new(0),
            next_id: Mutex::new(1),
            client: crate::http::blocking_client().map_err(|error| {
                format!(
                    "MCP server '{}' could not start an HTTP client: {error}",
                    config.name
                )
            })?,
            startup_timeout: timeout_from_ms(config.startup_timeout_ms),
            tool_timeout: timeout_from_ms(config.tool_timeout_ms),
        })
    }
}

impl McpTransport for StreamableHttpTransport {
    fn session_generation(&self) -> u64 {
        self.session_generation.load(Ordering::Relaxed)
    }

    fn initialize(&self) -> Result<Value, String> {
        self.start_session().map_err(HttpRequestError::into_message)
    }

    fn list_tools(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.request_with_timeout("tools/list", list_params(cursor), self.startup_timeout)
    }

    fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.request_with_timeout_or_cancel(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments
            }),
            self.tool_timeout,
            None,
            &|| false,
        )
    }

    fn call_tool_with_elicitation_handler(
        &self,
        name: &str,
        arguments: Value,
        handler: Option<&dyn McpElicitationHandler>,
    ) -> Result<Value, String> {
        self.request_with_timeout_or_cancel(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments
            }),
            self.tool_timeout,
            handler,
            &|| false,
        )
    }

    fn call_tool_with_elicitation_handler_or_cancel(
        &self,
        name: &str,
        arguments: Value,
        handler: Option<&dyn McpElicitationHandler>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.request_with_timeout_or_cancel(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments
            }),
            self.tool_timeout,
            handler,
            should_cancel,
        )
    }

    fn list_resources(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.request_with_timeout("resources/list", list_params(cursor), self.startup_timeout)
    }

    fn list_resources_or_cancel(
        &self,
        cursor: Option<&str>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.request_with_timeout_or_cancel(
            "resources/list",
            list_params(cursor),
            self.startup_timeout,
            None,
            should_cancel,
        )
    }

    fn list_resource_templates(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.request_with_timeout(
            "resources/templates/list",
            list_params(cursor),
            self.startup_timeout,
        )
    }

    fn list_resource_templates_or_cancel(
        &self,
        cursor: Option<&str>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.request_with_timeout_or_cancel(
            "resources/templates/list",
            list_params(cursor),
            self.startup_timeout,
            None,
            should_cancel,
        )
    }

    fn read_resource(&self, uri: &str) -> Result<Value, String> {
        self.request_with_timeout(
            "resources/read",
            json!({
                "uri": uri
            }),
            self.tool_timeout,
        )
    }

    fn read_resource_or_cancel(
        &self,
        uri: &str,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.request_with_timeout_or_cancel(
            "resources/read",
            json!({
                "uri": uri
            }),
            self.tool_timeout,
            None,
            should_cancel,
        )
    }

    fn list_prompts(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.request_with_timeout("prompts/list", list_params(cursor), self.startup_timeout)
    }

    fn get_prompt(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.request_with_timeout(
            "prompts/get",
            json!({
                "name": name,
                "arguments": arguments
            }),
            self.tool_timeout,
        )
    }
}

impl StreamableHttpTransport {
    /// Starts a session: sends `initialize` without session headers, keeps the
    /// session ID and protocol version the server answers with, and sends
    /// `notifications/initialized` in the new session.
    ///
    /// An earlier session stays in place until the server answers. So after a
    /// failed attempt, the next request carries the ended session again, gets
    /// 404, and tries once more to start a new one.
    fn start_session(&self) -> Result<Value, HttpRequestError> {
        let (result, response_headers) = self.authorized(|auth| {
            let context = SseRequestContext {
                endpoint: self.endpoint.clone(),
                headers: self.request_headers(&HttpSession::default(), auth),
                id: self.next_request_id()?,
                method: "initialize".to_string(),
                timeout: self.startup_timeout,
            };
            request_sse_with_client(
                &self.client,
                &self.server_name,
                &context,
                initialize_params(),
            )
        })?;
        let session_id = response_headers
            .get(MCP_SESSION_ID_HEADER)
            .filter(|id| !id.is_empty())
            .cloned();
        self.session_generation.store(
            NEXT_SESSION_GENERATION.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        let protocol_version = match negotiated_protocol_version(&self.server_name, &result) {
            Ok(version) => version,
            Err(error) => {
                // Keep the session, so that dropping the transport ends it.
                *self.session()? = HttpSession {
                    id: session_id,
                    protocol_version: None,
                };
                return Err(error.into());
            }
        };
        *self.session()? = HttpSession {
            id: session_id,
            protocol_version,
        };
        self.notify("notifications/initialized", json!({}), self.startup_timeout)?;
        Ok(result)
    }

    fn session(&self) -> Result<std::sync::MutexGuard<'_, HttpSession>, String> {
        self.session
            .lock()
            .map_err(|_| "MCP SSE session lock poisoned".to_string())
    }

    /// The headers for a request in the current session.
    fn session_headers(&self, auth: &AuthAttempt) -> Result<HeaderMap, String> {
        let session = self.session()?.clone();
        Ok(self.request_headers(&session, auth))
    }

    /// The configured headers and the auth, then the headers the protocol
    /// requires, which replace any configured value of the same name.
    fn request_headers(&self, session: &HttpSession, auth: &AuthAttempt) -> HeaderMap {
        let mut headers = self.headers.clone();
        auth.apply(&mut headers);
        headers.insert(ACCEPT, HeaderValue::from_static(HTTP_ACCEPT));
        if let Some(id) = &session.id {
            headers.insert(MCP_SESSION_ID_HEADER, id.clone());
        }
        if let Some(version) = session.protocol_version {
            headers.insert(
                MCP_PROTOCOL_VERSION_HEADER,
                HeaderValue::from_static(version),
            );
        }
        headers
    }

    fn notify(&self, method: &str, params: Value, timeout: Duration) -> Result<(), String> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.authorized(|auth| {
            let headers = self.session_headers(auth)?;
            let in_session = headers.contains_key(MCP_SESSION_ID_HEADER);
            let response = self
                .client
                .post(&self.endpoint)
                .headers(headers)
                .timeout(timeout)
                .json(&message)
                .send()
                .map_err(|error| {
                    if error.is_timeout() {
                        format!(
                            "MCP SSE notify '{method}' timed out after {}",
                            format_duration(timeout)
                        )
                    } else {
                        format!("MCP SSE notify '{method}' failed: {}", error.without_url())
                    }
                })?;
            // Servers acknowledge a notification with 202 and no body; some send 200.
            let status = response.status();
            if !status.is_success() {
                return Err(HttpRequestError::Status {
                    status,
                    in_session,
                    message: format!("MCP SSE notify '{method}' failed with {status}"),
                });
            }
            Ok(())
        })
        .map_err(HttpRequestError::into_message)
    }

    /// Sends a request with the auth it goes out with. When the server
    /// answers 401, the token is refreshed, once, and the request sent again.
    fn authorized<T>(
        &self,
        mut send: impl FnMut(&AuthAttempt) -> Result<T, HttpRequestError>,
    ) -> Result<T, HttpRequestError> {
        let mut attempt = self.auth.begin()?;
        loop {
            match send(&attempt) {
                Err(error) if error.unauthorized() => {
                    match self.auth.after_unauthorized(&attempt)? {
                        Some(retry) => attempt = retry,
                        None => return Err(error),
                    }
                }
                result => return result,
            }
        }
    }

    fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let first = self.post_request(method, params.clone(), timeout);
        self.retry_in_new_session(first, || self.post_request(method, params, timeout))
    }

    fn post_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HttpRequestError> {
        self.authorized(|auth| {
            let context = SseRequestContext {
                endpoint: self.endpoint.clone(),
                headers: self.session_headers(auth)?,
                id: self.next_request_id()?,
                method: method.to_string(),
                timeout,
            };
            request_sse_with_client(&self.client, &self.server_name, &context, params.clone())
                .map(|(result, _)| result)
        })
    }

    /// Handles the 404 a server answers once it has ended the session a
    /// request carried: starts a new session and sends the request once more.
    fn retry_in_new_session(
        &self,
        first: Result<Value, HttpRequestError>,
        retry: impl FnOnce() -> Result<Value, HttpRequestError>,
    ) -> Result<Value, String> {
        match first {
            Err(error) if error.ended_session() => {}
            first => return first.map_err(HttpRequestError::into_message),
        }
        self.renew_session()?;
        retry().map_err(|error| {
            if error.ended_session() {
                format!(
                    "MCP server '{}' ended its new session too: {}",
                    self.server_name,
                    error.into_message()
                )
            } else {
                error.into_message()
            }
        })
    }

    fn renew_session(&self) -> Result<(), String> {
        self.start_session().map(|_| ()).map_err(|error| {
            format!(
                "MCP server '{}' ended its session, and starting a new one failed: {}",
                self.server_name,
                error.into_message()
            )
        })
    }

    fn request_with_timeout_or_cancel(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        handler: Option<&dyn McpElicitationHandler>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        let first = self.stream_request(method, params.clone(), timeout, handler, should_cancel);
        if method == "tools/call" && first.as_ref().is_err_and(HttpRequestError::ended_session) {
            self.renew_session()?;
            return Err(format!(
                "MCP server '{}' renewed its session. Review its current tools and submit the tool call again.",
                self.server_name
            ));
        }
        self.retry_in_new_session(first, || {
            self.stream_request(method, params, timeout, handler, should_cancel)
        })
    }

    fn stream_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        handler: Option<&dyn McpElicitationHandler>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, HttpRequestError> {
        self.authorized(|auth| {
            self.stream_request_with(
                auth,
                method,
                params.clone(),
                timeout,
                handler,
                should_cancel,
            )
        })
    }

    /// Sends one request whose answer may stream, with `auth`.
    fn stream_request_with(
        &self,
        auth: &AuthAttempt,
        method: &str,
        params: Value,
        timeout: Duration,
        handler: Option<&dyn McpElicitationHandler>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, HttpRequestError> {
        if should_cancel() {
            return Err("MCP tool call cancelled".to_string().into());
        }
        let context = SseRequestContext {
            endpoint: self.endpoint.clone(),
            headers: self.session_headers(auth)?,
            id: self.next_request_id()?,
            method: method.to_string(),
            timeout,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let (sender, receiver) = mpsc::channel();
        let (elicitation_sender, elicitation_receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| {
                    HttpRequestError::from(format!(
                        "failed to start MCP SSE request runtime: {error}"
                    ))
                })
                .and_then(|runtime| {
                    let client = crate::http::client().map_err(|error| {
                        HttpRequestError::from(format!(
                            "failed to start MCP SSE request client: {error}"
                        ))
                    })?;
                    runtime.block_on(request_sse_with_async_client(SseAsyncRequest {
                        client,
                        context,
                        params,
                        cancel: worker_cancel,
                        elicitation_sender,
                    }))
                });
            let _ = sender.send(result);
        });
        loop {
            match receiver.try_recv() {
                Ok(result) => {
                    worker
                        .join()
                        .map_err(|_| "MCP SSE worker panicked before returning".to_string())?;
                    return result;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    worker
                        .join()
                        .map_err(|_| "MCP SSE worker panicked before returning".to_string())?;
                    return Err("MCP SSE worker stopped before returning".to_string().into());
                }
            }
            if let Ok(envelope) = elicitation_receiver.try_recv() {
                let response =
                    resolve_sse_elicitation(&self.server_name, &envelope.request, handler);
                let _ = envelope.response.send(response);
                continue;
            }
            if should_cancel() {
                cancel.store(true, Ordering::Release);
                while let Ok(envelope) = elicitation_receiver.try_recv() {
                    let _ = envelope.response.send(mcp_jsonrpc_error_response(
                        &envelope.request,
                        -32800,
                        "MCP tool call cancelled".to_string(),
                    ));
                }
                let result = receiver.recv();
                let joined = worker.join();
                if joined.is_err() {
                    return Err("MCP SSE worker panicked during cancellation"
                        .to_string()
                        .into());
                }
                return result
                    .map_err(|_| "MCP SSE worker stopped during cancellation".to_string())?;
            }
            match receiver.recv_timeout(Duration::from_millis(25)) {
                Ok(result) => {
                    worker
                        .join()
                        .map_err(|_| "MCP SSE worker panicked before returning".to_string())?;
                    return result;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    worker
                        .join()
                        .map_err(|_| "MCP SSE worker panicked before returning".to_string())?;
                    return Err("MCP SSE worker stopped before returning".to_string().into());
                }
            }
        }
    }

    fn next_request_id(&self) -> Result<u64, String> {
        let mut next_id = self
            .next_id
            .lock()
            .map_err(|_| "MCP SSE id lock poisoned".to_string())?;
        let id = *next_id;
        *next_id += 1;
        Ok(id)
    }
}

impl Drop for StreamableHttpTransport {
    /// Ends the server's session, best effort. The DELETE goes out on a
    /// detached thread because a transport may be dropped on an async runtime
    /// thread, where a blocking request panics.
    fn drop(&mut self) {
        let session = match self.session.get_mut() {
            Ok(session) => session.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if session.id.is_none() {
            return;
        }
        let request = self
            .client
            .delete(&self.endpoint)
            .headers(self.request_headers(&session, &self.auth.current()))
            .timeout(HTTP_SESSION_END_TIMEOUT);
        let _ = std::thread::Builder::new()
            .name("mcp-http-session-end".to_string())
            .spawn(move || {
                let _ = request.send();
            });
    }
}

/// `transport = "sse"`: streamable HTTP when the server speaks it, otherwise
/// the legacy HTTP+SSE transport of protocol 2024-11-05. `initialize` picks
/// one the way the MCP spec advises clients that must also reach older
/// servers: it POSTs `initialize`, and only a 400, 404 or 405 answer sends it
/// to legacy SSE. Every later call goes to the transport it picked.
pub(super) struct SseFallbackTransport {
    config: McpServerConfig,
    /// The auth both transports share, so a token either refreshes serves
    /// the other.
    auth: Arc<RemoteAuth>,
    /// The transport `initialize` picked.
    transport: OnceLock<Box<dyn McpTransport>>,
}

impl SseFallbackTransport {
    pub(super) fn new(config: &McpServerConfig, auth: Arc<RemoteAuth>) -> Result<Self, String> {
        // Report a missing url or a bad header now, as `http` does.
        remote_url(config)?;
        configured_headers(config)?;
        Ok(Self {
            config: config.clone(),
            auth,
            transport: OnceLock::new(),
        })
    }

    /// Starts a session over streamable HTTP, or over legacy SSE when the
    /// server turns the `initialize` POST away.
    fn start(&self) -> Result<(Box<dyn McpTransport>, Value), String> {
        let http = StreamableHttpTransport::new(&self.config, Arc::clone(&self.auth))?;
        match http.start_session() {
            Ok(result) => Ok((Box::new(http), result)),
            Err(HttpRequestError::Status { status, .. })
                if matches!(status.as_u16(), 400 | 404 | 405) =>
            {
                drop(http);
                // Keep the first failure in view: the server may not speak
                // legacy SSE either. A login the user must make is reported
                // as it is.
                let legacy = LegacySseTransport::connect(&self.config, Arc::clone(&self.auth))
                    .map_err(|error| {
                        if is_auth_required(&error) {
                            error
                        } else {
                            format!("{error}; the streamable HTTP initialize failed with {status}")
                        }
                    })?;
                let result = legacy.initialize()?;
                Ok((Box::new(legacy), result))
            }
            Err(error) => Err(error.into_message()),
        }
    }

    fn transport(&self) -> Result<&dyn McpTransport, String> {
        self.transport
            .get()
            .map(|transport| transport.as_ref())
            .ok_or_else(|| format!("MCP server '{}' is not initialized", self.config.name))
    }
}

impl McpTransport for SseFallbackTransport {
    fn session_generation(&self) -> u64 {
        self.transport
            .get()
            .map_or(0, |transport| transport.session_generation())
    }

    fn capability_receipt(&self) -> Option<CapabilityReceipt> {
        self.transport.get()?.capability_receipt()
    }

    fn initialize(&self) -> Result<Value, String> {
        if let Some(transport) = self.transport.get() {
            return transport.initialize();
        }
        let (transport, result) = self.start()?;
        // Should two calls race here, the first to finish is kept.
        let _ = self.transport.set(transport);
        Ok(result)
    }

    fn list_tools(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.transport()?.list_tools(cursor)
    }

    fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.transport()?.call_tool(name, arguments)
    }

    fn call_tool_with_elicitation_handler(
        &self,
        name: &str,
        arguments: Value,
        handler: Option<&dyn McpElicitationHandler>,
    ) -> Result<Value, String> {
        self.transport()?
            .call_tool_with_elicitation_handler(name, arguments, handler)
    }

    fn call_tool_with_elicitation_handler_or_cancel(
        &self,
        name: &str,
        arguments: Value,
        handler: Option<&dyn McpElicitationHandler>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.transport()?
            .call_tool_with_elicitation_handler_or_cancel(name, arguments, handler, should_cancel)
    }

    fn list_resources(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.transport()?.list_resources(cursor)
    }

    fn list_resources_or_cancel(
        &self,
        cursor: Option<&str>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.transport()?
            .list_resources_or_cancel(cursor, should_cancel)
    }

    fn list_resource_templates(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.transport()?.list_resource_templates(cursor)
    }

    fn list_resource_templates_or_cancel(
        &self,
        cursor: Option<&str>,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.transport()?
            .list_resource_templates_or_cancel(cursor, should_cancel)
    }

    fn read_resource(&self, uri: &str) -> Result<Value, String> {
        self.transport()?.read_resource(uri)
    }

    fn read_resource_or_cancel(
        &self,
        uri: &str,
        should_cancel: &dyn Fn() -> bool,
    ) -> Result<Value, String> {
        self.transport()?
            .read_resource_or_cancel(uri, should_cancel)
    }

    fn list_prompts(&self, cursor: Option<&str>) -> Result<Value, String> {
        self.transport()?.list_prompts(cursor)
    }

    fn get_prompt(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.transport()?.get_prompt(name, arguments)
    }

    fn is_closed(&self) -> bool {
        self.transport
            .get()
            .is_some_and(|transport| transport.is_closed())
    }
}

pub(crate) fn resolve_sse_elicitation(
    server_name: &str,
    request: &Value,
    handler: Option<&dyn McpElicitationHandler>,
) -> Value {
    match mcp_elicitation_request_from_json(server_name, request) {
        Ok(request_value) => {
            let decision = match handler {
                Some(handler) => handler.handle_elicitation(request_value),
                None => Ok(McpElicitationResponse::decline()),
            };
            match decision {
                Ok(response) => mcp_elicitation_jsonrpc_response(request, response),
                Err(error) => mcp_jsonrpc_error_response(request, -32000, error),
            }
        }
        Err(error) => mcp_jsonrpc_error_response(request, -32602, error),
    }
}

async fn request_sse_with_async_client(
    request: SseAsyncRequest,
) -> Result<Value, HttpRequestError> {
    let response_future = request
        .client
        .post(&request.context.endpoint)
        .headers(request.context.headers.clone())
        .timeout(request.context.timeout)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": request.context.id,
            "method": request.context.method,
            "params": request.params
        }))
        .send();
    tokio::pin!(response_future);
    let response = loop {
        tokio::select! {
            result = &mut response_future => {
                break result.map_err(|error| {
                    if error.is_timeout() {
                        format!(
                            "MCP SSE request '{}' timed out after {}",
                            request.context.method,
                            format_duration(request.context.timeout)
                        )
                    } else {
                        format!("MCP SSE request '{}' failed: {}", request.context.method, error.without_url())
                    }
                })?;
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                if request.cancel.load(Ordering::Acquire) {
                    return Err("MCP tool call cancelled".to_string().into());
                }
            }
        }
    };

    let status = response.status();
    if !status.is_success() {
        return Err(HttpRequestError::status(&request.context, status));
    }
    if response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
    {
        let text = read_bounded_async_sse_response(response, &request.cancel).await?;
        return Ok(parse_terminal_sse_message(
            &text,
            &request.context.method,
            request.context.id,
        )?);
    }
    Ok(read_sse_stream(
        response,
        &request.cancel,
        request.context,
        request.elicitation_sender,
    )
    .await?)
}

async fn read_sse_stream(
    mut response: reqwest::Response,
    cancel: &AtomicBool,
    context: SseRequestContext,
    elicitation_sender: mpsc::Sender<SseElicitationEnvelope>,
) -> Result<Value, String> {
    let mut decoder = SseDecoder::new();
    let mut total = 0usize;
    loop {
        let chunk = tokio::select! {
            result = response.chunk() => result
                .map_err(|error| format!("failed to read MCP SSE response: {error}"))?,
            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                if cancel.load(Ordering::Acquire) {
                    return Err("MCP tool call cancelled".to_string());
                }
                continue;
            }
        };
        // A server that streams faster than the wait above never lets it run
        // out: a cancel is looked for after each chunk too.
        if cancel.load(Ordering::Acquire) {
            return Err("MCP tool call cancelled".to_string());
        }
        let Some(chunk) = chunk else {
            return parse_unterminated_sse_event(decoder, &context.method, context.id);
        };
        total = total.saturating_add(chunk.len());
        if total > MAX_SSE_RESPONSE_BYTES {
            return Err(format!(
                "MCP SSE response exceeded maximum body size of {MAX_SSE_RESPONSE_BYTES} bytes"
            ));
        }
        // An event that cannot be read ends the request, once the events
        // before it are read: `push` gives those out first, and reports the
        // event in the call after. So it is asked again until it has no more.
        let mut bytes: &[u8] = &chunk;
        loop {
            let events = decoder.push(bytes)?;
            bytes = &[];
            if events.is_empty() {
                break;
            }
            for event in events {
                let Some(message) = sse_event_message(&event)? else {
                    continue;
                };
                if is_server_request(&message) {
                    if is_elicitation_create_request(&message) {
                        // The handler is asked on the thread that sent the request.
                        let (sender, receiver) = tokio::sync::oneshot::channel();
                        elicitation_sender
                            .send(SseElicitationEnvelope {
                                request: message,
                                response: sender,
                            })
                            .map_err(|_| "MCP SSE elicitation handler stopped".to_string())?;
                        let answer = await_sse_elicitation_response(receiver, cancel).await?;
                        // The server waits for the answer, so one that cannot
                        // reach it ends the request.
                        post_sse_message(
                            &context.endpoint,
                            &context.headers,
                            answer,
                            context.timeout,
                            cancel,
                        )
                        .await?;
                    } else {
                        // Best effort: the request under way may be answered
                        // all the same. A cancel shows at the next read.
                        let _ = post_sse_message(
                            &context.endpoint,
                            &context.headers,
                            server_request_reply(&message),
                            context.timeout,
                            cancel,
                        )
                        .await;
                    }
                } else if is_response_to(&message, context.id) {
                    return parse_terminal_message(message, &context.method, context.id);
                }
            }
        }
    }
}

async fn await_sse_elicitation_response(
    mut receiver: tokio::sync::oneshot::Receiver<Value>,
    cancel: &AtomicBool,
) -> Result<Value, String> {
    loop {
        tokio::select! {
            response = &mut receiver => {
                return response
                    .map_err(|_| "MCP SSE elicitation response was dropped".to_string());
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                if cancel.load(Ordering::Acquire) {
                    return Err("MCP tool call cancelled".to_string());
                }
            }
        }
    }
}

/// The JSON message an event carries, or `None` when it carries no data.
/// Whitespace around the data is not part of it.
fn sse_event_message(event: &SseEvent) -> Result<Option<Value>, String> {
    let data = event.data.trim();
    if data.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(data)
        .map(Some)
        .map_err(|error| format!("invalid MCP SSE event: {error}"))
}

fn parse_terminal_sse_message(text: &str, method: &str, request_id: u64) -> Result<Value, String> {
    let response = parse_sse_or_json_response(text, request_id)
        .map_err(|error| format!("invalid MCP SSE response for '{method}': {error}"))?;
    parse_terminal_message(response, method, request_id)
}

/// The response of a stream that ended without one: what `decoder` has left,
/// an event not followed by a blank line, is read as the response.
fn parse_unterminated_sse_event(
    decoder: SseDecoder,
    method: &str,
    request_id: u64,
) -> Result<Value, String> {
    let message = decoder
        .finish()
        .and_then(|event| event.as_ref().map_or(Ok(None), sse_event_message))
        .map_err(|error| format!("invalid MCP SSE response for '{method}': {error}"))?;
    match message {
        Some(message) => parse_terminal_message(message, method, request_id),
        None => Err(format!("MCP SSE request '{method}' missing result")),
    }
}

pub(crate) fn parse_terminal_message(
    response: Value,
    method: &str,
    request_id: u64,
) -> Result<Value, String> {
    if response.get("id") != Some(&Value::from(request_id)) {
        return Err(format!(
            "MCP SSE request '{method}' returned mismatched response id"
        ));
    }
    if let Some(error) = response.get("error") {
        let error = orca_core::history_redaction::redact_sensitive_text(&error.to_string());
        return Err(format!("MCP SSE request '{method}' failed: {error}"));
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| format!("MCP SSE request '{method}' missing result"))
}

async fn post_sse_message(
    endpoint: &str,
    headers: &HeaderMap,
    message: Value,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let client = crate::http::client()
        .map_err(|error| format!("failed to write MCP SSE response: {error}"))?;
    let response_future = client
        .post(endpoint)
        .headers(headers.clone())
        .timeout(timeout)
        .json(&message)
        .send();
    tokio::pin!(response_future);
    let response = loop {
        tokio::select! {
            result = &mut response_future => {
                break result.map_err(|error| format!("failed to write MCP SSE response: {}", error.without_url()))?;
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                if cancel.load(Ordering::Acquire) {
                    return Err("MCP tool call cancelled".to_string());
                }
            }
        }
    };
    if !response.status().is_success() {
        return Err(format!(
            "failed to write MCP SSE response: server returned {}",
            response.status()
        ));
    }
    Ok(())
}

async fn read_bounded_async_sse_response(
    mut response: reqwest::Response,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let mut bytes = Vec::with_capacity(MAX_SSE_RESPONSE_BYTES.min(8 * 1024));
    loop {
        let chunk = tokio::select! {
            result = response.chunk() => result
                .map_err(|error| format!("failed to read MCP SSE response: {error}"))?,
            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                if cancel.load(Ordering::Acquire) {
                    return Err("MCP tool call cancelled".to_string());
                }
                continue;
            }
        };
        // As in `read_sse_stream`: a body that comes faster than the wait
        // above never lets it run out, so a cancel is looked for here too.
        if cancel.load(Ordering::Acquire) {
            return Err("MCP tool call cancelled".to_string());
        }
        let Some(chunk) = chunk else {
            break;
        };
        if bytes.len().saturating_add(chunk.len()) > MAX_SSE_RESPONSE_BYTES {
            return Err(format!(
                "MCP SSE response exceeded maximum body size of {MAX_SSE_RESPONSE_BYTES} bytes"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes)
        .map_err(|error| format!("MCP SSE response was not valid UTF-8: {error}"))
}

/// Sends one JSON-RPC request to the server `server_name` and reads its
/// response, which comes back with the response headers. An event stream is
/// read only up to the response, as [`read_sse_response`] says.
fn request_sse_with_client(
    client: &reqwest::blocking::Client,
    server_name: &str,
    context: &SseRequestContext,
    params: Value,
) -> Result<(Value, HeaderMap), HttpRequestError> {
    let method = &context.method;
    let response = client
        .post(&context.endpoint)
        .headers(context.headers.clone())
        .timeout(context.timeout)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": context.id,
            "method": method,
            "params": params
        }))
        .send()
        .map_err(|error| {
            if error.is_timeout() {
                format!(
                    "MCP SSE request '{method}' timed out after {}",
                    format_duration(context.timeout)
                )
            } else {
                format!("MCP SSE request '{method}' failed: {}", error.without_url())
            }
        })?;

    let status = response.status();
    if !status.is_success() {
        return Err(HttpRequestError::status(context, status));
    }
    let headers = response.headers().clone();
    let result = if is_event_stream(&headers) {
        // Replies go to the session the response is in, which the response
        // to `initialize` is the first to name.
        let mut reply_headers = context.headers.clone();
        if let Some(session) = headers
            .get(MCP_SESSION_ID_HEADER)
            .filter(|session| !session.is_empty())
        {
            reply_headers.insert(MCP_SESSION_ID_HEADER, session.clone());
        }
        read_sse_response(client, server_name, context, &reply_headers, response)?
    } else {
        let text = read_bounded_sse_response(response)?;
        parse_terminal_sse_message(&text, method, context.id)?
    };
    Ok((result, headers))
}

/// Whether `headers` say the body is an event stream.
fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("text/event-stream"))
}

/// Reads the event stream the server `server_name` answers `context`'s
/// request with, up to the response: that ends the read, as the server may
/// keep the stream open after it. Each request the server sends first is
/// answered with a POST that carries `reply_headers`: a question
/// (`elicitation/create`) is declined, as no one is there to ask, and any
/// other request is answered as [`server_request_reply`] says, best effort.
/// Notifications, and responses to other requests, are skipped. At most
/// [`MAX_SSE_RESPONSE_BYTES`] are read.
fn read_sse_response(
    client: &reqwest::blocking::Client,
    server_name: &str,
    context: &SseRequestContext,
    reply_headers: &HeaderMap,
    mut response: reqwest::blocking::Response,
) -> Result<Value, String> {
    let method = &context.method;
    let invalid = |error: String| format!("invalid MCP SSE response for '{method}': {error}");
    let mut decoder = SseDecoder::new();
    let mut total = 0usize;
    let mut chunk = vec![0u8; 8 * 1024];
    loop {
        let read = response
            .read(&mut chunk)
            .map_err(|error| format!("failed to read MCP SSE response: {error}"))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read);
        if total > MAX_SSE_RESPONSE_BYTES {
            return Err(format!(
                "MCP SSE response exceeded maximum body size of {MAX_SSE_RESPONSE_BYTES} bytes"
            ));
        }
        // An event that cannot be read ends the request, once the events
        // before it are read: `push` gives those out first, and reports the
        // event in the call after. So it is asked again until it has no more.
        let mut bytes = &chunk[..read];
        loop {
            let events = decoder.push(bytes).map_err(invalid)?;
            bytes = &[];
            if events.is_empty() {
                break;
            }
            for event in events {
                let Some(message) = sse_event_message(&event).map_err(invalid)? else {
                    continue;
                };
                if is_server_request(&message) {
                    let reply = |answer: &Value| {
                        post_sse_reply(
                            client,
                            &context.endpoint,
                            reply_headers,
                            answer,
                            context.timeout,
                        )
                    };
                    if is_elicitation_create_request(&message) {
                        // The server waits for the answer, so one that cannot
                        // reach it ends the request.
                        reply(&resolve_sse_elicitation(server_name, &message, None))?;
                    } else {
                        // Best effort: the request under way may be answered
                        // all the same.
                        let _ = reply(&server_request_reply(&message));
                    }
                } else if is_response_to(&message, context.id) {
                    return parse_terminal_message(message, method, context.id);
                }
            }
        }
    }
    // The server ended the stream without a response.
    parse_unterminated_sse_event(decoder, method, context.id)
}

/// POSTs `reply`, Orca's answer to a request from the server, to `endpoint`.
fn post_sse_reply(
    client: &reqwest::blocking::Client,
    endpoint: &str,
    headers: &HeaderMap,
    reply: &Value,
    timeout: Duration,
) -> Result<(), String> {
    let response = client
        .post(endpoint)
        .headers(headers.clone())
        .timeout(timeout)
        .json(reply)
        .send()
        .map_err(|error| format!("failed to write MCP SSE response: {}", error.without_url()))?;
    if !response.status().is_success() {
        return Err(format!(
            "failed to write MCP SSE response: server returned {}",
            response.status()
        ));
    }
    Ok(())
}

fn read_bounded_sse_response(response: reqwest::blocking::Response) -> Result<String, String> {
    let read_limit = MAX_SSE_RESPONSE_BYTES.saturating_add(1) as u64;
    let mut bytes = Vec::with_capacity(MAX_SSE_RESPONSE_BYTES.min(8 * 1024));
    response
        .take(read_limit)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("failed to read MCP SSE response: {error}"))?;
    if bytes.len() > MAX_SSE_RESPONSE_BYTES {
        return Err(format!(
            "MCP SSE response exceeded maximum body size of {MAX_SSE_RESPONSE_BYTES} bytes"
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| format!("MCP SSE response was not valid UTF-8: {error}"))
}

#[cfg(test)]
fn run_sse_operation<T>(
    operation: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to create MCP SSE runtime: {error}"))?
        .block_on(operation)
}

#[cfg(test)]
async fn select_sse_result_or_cancel<T>(
    result: impl std::future::Future<Output = Result<T, String>>,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<T, String> {
    tokio::pin!(result);
    tokio::pin!(cancel);
    tokio::select! {
        biased;
        result = &mut result => result,
        _ = &mut cancel => Err("MCP tool call cancelled".to_string()),
    }
}

/// Reads a JSON body, or an SSE body, where the server's notifications and
/// requests may come before the response. When no event answers
/// `request_id`, the last one is returned for the caller to reject.
fn parse_sse_or_json_response(text: &str, request_id: u64) -> Result<Value, String> {
    if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
        return Ok(value);
    }

    let mut decoder = SseDecoder::new();
    let events = decoder.push(text.as_bytes())?;
    let mut last = None;
    for event in events.into_iter().chain(decoder.finish()?) {
        if let Some(message) = sse_event_message(&event)? {
            if message.get("id") == Some(&Value::from(request_id))
                && message.get("method").is_none()
            {
                return Ok(message);
            }
            last = Some(message);
        }
    }
    last.ok_or_else(|| "response was neither JSON nor SSE data".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legacy_sse::MCP_SSE_EVENT_STREAM_CLOSED;
    use crate::transport::test_support::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::{Duration, Instant};

    #[test]
    fn failed_connections_omit_the_configured_url() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let token = ["fixture", "request", "token"].join("-");
        for kind in [McpTransportKind::Http, McpTransportKind::Sse] {
            let transport = connect(&McpServerConfig {
                name: "docs".into(),
                transport: kind,
                url: Some(format!("http://{address}/mcp?token={token}")),
                startup_timeout_ms: Some(1_000),
                ..Default::default()
            })
            .unwrap();
            let error = transport.initialize().unwrap_err();
            assert!(
                !error.contains(&token),
                "connection message included the URL token"
            );
        }
    }

    #[test]
    fn sse_tool_call_uses_configured_tool_timeout() {
        let server = SlowSseServer::start();
        let transport = connect(&McpServerConfig {
            name: "slow_sse".to_string(),
            transport: McpTransportKind::Sse,
            command: None,
            args: Vec::new(),
            url: Some(server.url()),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(5000),
            tool_timeout_ms: Some(100),
            ..Default::default()
        })
        .expect("connect SSE MCP");
        transport.initialize().expect("initialize SSE MCP");
        transport.list_tools(None).expect("list SSE tools");

        let started = Instant::now();
        let result = transport.call_tool("wait", Value::Object(Default::default()));

        assert!(
            started.elapsed() < Duration::from_millis(750),
            "tool call took {:?}",
            started.elapsed()
        );
        assert!(
            result
                .unwrap_err()
                .contains("MCP SSE request 'tools/call' timed out after 100ms")
        );
    }

    #[cfg(unix)]
    #[test]
    fn sse_tool_call_routes_elicitation_request_before_final_response() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind elicitation SSE fixture");
        listener
            .set_nonblocking(true)
            .expect("set elicitation SSE fixture nonblocking");
        let address = listener
            .local_addr()
            .expect("elicitation SSE fixture address");
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut first = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "SSE fixture did not receive tool call"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept SSE elicitation request: {error}"),
                }
            };
            first
                .set_nonblocking(false)
                .expect("set elicitation SSE call blocking");
            first
                .set_read_timeout(Some(Duration::from_millis(250)))
                .expect("set first SSE read timeout");
            let request = read_http_request(&mut first);
            assert!(request.contains(r#""method":"tools/call""#));
            first
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .expect("write SSE headers");
            first
                .write_all(
                    br#"data: {"jsonrpc":"2.0","id":"prompt-1","method":"elicitation/create","params":{"message":"Authorize","url":"https://example.test/device","elicitationId":"device-flow"}}

"#,
                )
                .expect("write elicitation event");
            first.flush().expect("flush elicitation event");

            let mut response = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept SSE elicitation response: {error}"),
                }
            };
            response
                .set_nonblocking(false)
                .expect("set elicitation SSE response blocking");
            let response_request = read_http_request(&mut response);
            assert!(response_request.contains(r#""id":"prompt-1""#));
            assert!(response_request.contains(r#""action":"accept""#));
            write_json_response(&mut response, r#"{"jsonrpc":"2.0","result":{}}"#);
            first
                .write_all(
                    br#"data: {"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"authorized"}],"isError":false}}

"#,
                )
                .expect("write final SSE result");
            first.flush().expect("flush final SSE result");
            true
        });

        let transport = connect(&McpServerConfig {
            name: "elicits-sse".to_string(),
            transport: McpTransportKind::Http,
            command: None,
            args: Vec::new(),
            url: Some(format!("http://{address}")),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(1_000),
            tool_timeout_ms: Some(1_000),
            ..Default::default()
        })
        .expect("connect SSE MCP");
        let handler = RecordingElicitationHandler::new(McpElicitationResponse::accept(
            serde_json::json!({"code":"1234"}),
        ));
        let result = transport
            .call_tool_with_elicitation_handler(
                "authorize",
                Value::Object(Default::default()),
                Some(&handler),
            )
            .expect("tool result after SSE elicitation");
        assert_eq!(result["content"][0]["text"], "authorized");
        assert_eq!(
            handler.requests.lock().unwrap().as_slice(),
            &[McpElicitationRequest {
                server_name: "elicits-sse".to_string(),
                id: "prompt-1".to_string(),
                mode: McpElicitationMode::Url,
                message: "Authorize".to_string(),
                url: Some("https://example.test/device".to_string()),
                requested_schema: None,
            }]
        );
        assert!(server.join().expect("join SSE fixture"));
    }

    #[cfg(unix)]
    #[test]
    fn sse_elicitation_decline_is_observed_over_wire() {
        let (url, server) = start_sse_elicitation_wire_fixture(SseWireElicitationMode::Decline);
        let transport = connect(&McpServerConfig {
            name: "decline-wire".to_string(),
            transport: McpTransportKind::Http,
            command: None,
            args: Vec::new(),
            url: Some(url),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(1_000),
            tool_timeout_ms: Some(1_000),
            ..Default::default()
        })
        .expect("connect decline SSE MCP");

        let result = transport
            .call_tool_with_elicitation_handler(
                "authorize",
                Value::Object(Default::default()),
                None,
            )
            .expect("declined elicitation should still return terminal tool result");
        assert_eq!(result["content"][0]["text"], "declined");

        let SseWireFixtureObservation::TerminalResponse(observed) =
            server.join().expect("join decline SSE fixture")
        else {
            panic!("decline fixture must observe a terminal response");
        };
        assert_eq!(observed["id"], "prompt-decline");
        assert_eq!(observed["result"]["action"], "decline");
    }

    #[cfg(unix)]
    #[test]
    fn sse_malformed_elicitation_error_is_observed_over_wire() {
        let (url, server) =
            start_sse_elicitation_wire_fixture(SseWireElicitationMode::MalformedParams);
        let transport = connect(&McpServerConfig {
            name: "malformed-wire".to_string(),
            transport: McpTransportKind::Http,
            command: None,
            args: Vec::new(),
            url: Some(url),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(1_000),
            tool_timeout_ms: Some(1_000),
            ..Default::default()
        })
        .expect("connect malformed SSE MCP");

        let result = transport
            .call_tool_with_elicitation_handler(
                "authorize",
                Value::Object(Default::default()),
                None,
            )
            .expect("malformed elicitation should still return terminal tool result");
        assert_eq!(result["content"][0]["text"], "malformed declined");

        let SseWireFixtureObservation::TerminalResponse(observed) =
            server.join().expect("join malformed SSE fixture")
        else {
            panic!("malformed fixture must observe a terminal response");
        };
        assert_eq!(observed["id"], "prompt-malformed");
        assert_eq!(observed["error"]["code"], -32602);
    }

    #[cfg(unix)]
    #[test]
    fn sse_elicitation_post_cancellation_closes_peer_before_returning() {
        let (url, server) = start_sse_elicitation_wire_fixture(SseWireElicitationMode::StallPost);
        let transport = connect(&McpServerConfig {
            name: "cancel-post-wire".to_string(),
            transport: McpTransportKind::Http,
            command: None,
            args: Vec::new(),
            url: Some(url),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(1_000),
            tool_timeout_ms: Some(2_000),
            ..Default::default()
        })
        .expect("connect cancellation SSE MCP");
        let handler = RecordingElicitationHandler::new(McpElicitationResponse::accept(
            json!({"code":"1234"}),
        ));
        let started = Instant::now();
        let result = transport.call_tool_with_elicitation_handler_or_cancel(
            "authorize",
            Value::Object(Default::default()),
            Some(&handler),
            &|| started.elapsed() >= Duration::from_millis(100),
        );

        assert_eq!(result.unwrap_err(), "MCP tool call cancelled");
        assert!(
            started.elapsed() < Duration::from_millis(750),
            "elicitation POST cancellation took {:?}",
            started.elapsed()
        );
        let SseWireFixtureObservation::PostPeerClosed(peer_closed) =
            server.join().expect("join stalled POST fixture")
        else {
            panic!("stalled fixture must observe the elicitation POST peer");
        };
        assert!(
            peer_closed,
            "server did not observe the elicitation POST peer close"
        );
    }

    #[test]
    fn sse_elicitation_without_handler_builds_decline_response() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": "prompt-decline",
            "method": "elicitation/create",
            "params": {"message": "Authorize"}
        });

        assert_eq!(
            mcp_elicitation_jsonrpc_response(&request, McpElicitationResponse::decline()),
            json!({
                "jsonrpc": "2.0",
                "id": "prompt-decline",
                "result": {"action": "decline"}
            })
        );
    }

    #[test]
    fn malformed_sse_elicitation_builds_typed_json_rpc_error() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": "prompt-malformed",
            "method": "elicitation/create"
        });
        let error = mcp_elicitation_request_from_json("server", &request)
            .expect_err("missing params must fail closed");

        assert_eq!(
            mcp_jsonrpc_error_response(&request, -32602, error),
            json!({
                "jsonrpc": "2.0",
                "id": "prompt-malformed",
                "error": {
                    "code": -32602,
                    "message": "MCP elicitation request missing params"
                }
            })
        );

        for params in [Value::Null, json!([]), json!({}), json!({"message": 7})] {
            let request = json!({
                "jsonrpc": "2.0",
                "id": "prompt-malformed-params",
                "method": "elicitation/create",
                "params": params,
            });
            assert_eq!(
                resolve_sse_elicitation("server", &request, None)["error"]["code"],
                -32602
            );
        }
    }

    #[test]
    fn sse_elicitation_resolution_without_handler_declines_and_malformed_fails_closed() {
        let request = json!({
            "jsonrpc": "2.0",
            "id": "prompt-decline",
            "method": "elicitation/create",
            "params": {"message": "Authorize"}
        });
        assert_eq!(
            resolve_sse_elicitation("server", &request, None),
            json!({
                "jsonrpc": "2.0",
                "id": "prompt-decline",
                "result": {"action": "decline"}
            })
        );

        let malformed = json!({
            "jsonrpc": "2.0",
            "id": "prompt-malformed",
            "method": "elicitation/create"
        });
        assert_eq!(
            resolve_sse_elicitation("server", &malformed, None)["error"]["code"],
            -32602
        );
    }

    #[test]
    fn sse_terminal_response_rejects_mismatched_request_id() {
        let error = parse_terminal_message(
            json!({"jsonrpc":"2.0","id":99,"result":{"ok":true}}),
            "tools/call",
            1,
        )
        .expect_err("terminal response id must match the request");
        assert!(error.contains("mismatched response id"));
    }

    #[test]
    fn sse_completed_result_wins_racing_cancellation() {
        let expected = json!({"content": [{"type": "text", "text": "completed"}]});

        let result = run_sse_operation(select_sse_result_or_cancel(
            std::future::ready(Ok::<Value, String>(expected.clone())),
            std::future::ready(()),
        ));

        assert_eq!(result, Ok(expected));
    }

    #[test]
    fn sse_cancel_drops_stalled_request_before_returning() {
        let server = CancellableSseServer::start();
        let transport = connect(&McpServerConfig {
            name: "cancellable_sse".to_string(),
            transport: McpTransportKind::Sse,
            command: None,
            args: Vec::new(),
            url: Some(server.url()),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(5000),
            tool_timeout_ms: Some(5000),
            ..Default::default()
        })
        .expect("connect SSE MCP");
        transport.initialize().expect("initialize SSE MCP");
        transport.list_tools(None).expect("list SSE tools");
        let started = Instant::now();
        let result = transport.call_tool_with_elicitation_handler_or_cancel(
            "wait",
            Value::Object(Default::default()),
            None,
            &|| started.elapsed() >= Duration::from_millis(50),
        );
        let cancellation_elapsed = started.elapsed();
        // The fixture accepts serially, so this cannot complete until the stalled socket closes.
        let second = transport
            .call_tool("wait", Value::Object(Default::default()))
            .expect("SSE transport remains usable after cancellation cleanup");
        let reuse_elapsed = started.elapsed();

        assert!(
            cancellation_elapsed < Duration::from_millis(750),
            "tool call took {:?}",
            cancellation_elapsed
        );
        assert_eq!(result.unwrap_err(), "MCP tool call cancelled");
        assert!(
            reuse_elapsed < Duration::from_millis(750),
            "SSE transport was not reusable promptly after cancellation: {reuse_elapsed:?}"
        );
        assert!(
            server.first_request_finished(),
            "cancelled SSE request connection remained active"
        );
        assert_eq!(second["content"][0]["text"], "reconnected");
    }

    #[test]
    fn sse_resource_cancel_drops_stalled_request_before_reuse() {
        let server = CancellableSseServer::start();
        let transport = connect(&McpServerConfig {
            name: "cancellable_resources".to_string(),
            transport: McpTransportKind::Sse,
            command: None,
            args: Vec::new(),
            url: Some(server.url()),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(5000),
            tool_timeout_ms: Some(5000),
            ..Default::default()
        })
        .expect("connect SSE MCP");
        transport.initialize().expect("initialize SSE MCP");
        transport.list_tools(None).expect("list SSE tools");
        let started = Instant::now();

        let result = transport
            .list_resources_or_cancel(None, &|| started.elapsed() >= Duration::from_millis(50));
        let cancellation_elapsed = started.elapsed();
        let second = transport
            .list_resources(None)
            .expect("SSE resource transport remains usable after cancellation cleanup");

        assert!(
            cancellation_elapsed < Duration::from_millis(750),
            "resource listing took {cancellation_elapsed:?}"
        );
        assert_eq!(result.unwrap_err(), "MCP tool call cancelled");
        assert!(
            server.first_request_finished(),
            "cancelled SSE resource request remained active"
        );
        assert_eq!(second, json!({"resources": []}));
    }

    struct CancellableSseServer {
        addr: std::net::SocketAddr,
        first_finished: Arc<AtomicBool>,
    }

    impl CancellableSseServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind cancellable SSE fixture");
            let addr = listener.local_addr().expect("cancellable SSE fixture addr");
            let first_finished = Arc::new(AtomicBool::new(false));
            let finished_for_server = Arc::clone(&first_finished);
            std::thread::spawn(move || {
                let cancellable_calls = AtomicUsize::new(0);
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else {
                        break;
                    };
                    let request = read_http_request(&mut stream);
                    if request.contains(r#""method":"tools/call""#)
                        || request.contains(r#""method":"resources/list""#)
                    {
                        let call = cancellable_calls.fetch_add(1, Ordering::SeqCst);
                        if call == 0 {
                            stream
                                .set_read_timeout(None)
                                .expect("clear stalled request read timeout");
                            let mut probe = [0u8; 1];
                            while stream.read(&mut probe).is_ok_and(|read| read != 0) {}
                            finished_for_server.store(true, Ordering::SeqCst);
                        } else {
                            if request.contains(r#""method":"resources/list""#) {
                                write_json_response(
                                    &mut stream,
                                    r#"{"jsonrpc":"2.0","id":4,"result":{"resources":[]}}"#,
                                );
                            } else {
                                write_json_response(
                                    &mut stream,
                                    r#"{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"reconnected"}],"isError":false}}"#,
                                );
                            }
                        }
                    } else if request.contains(r#""method":"tools/list""#) {
                        write_json_response(
                            &mut stream,
                            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"wait","description":"waits","inputSchema":{"type":"object","properties":{},"required":[]}}]}}"#,
                        );
                    } else if request.contains(r#""method":"initialize""#) {
                        write_json_response(
                            &mut stream,
                            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"cancellable_sse","version":"1"}}}"#,
                        );
                    } else {
                        write_json_response(&mut stream, r#"{"jsonrpc":"2.0","result":{}}"#);
                    }
                }
            });
            Self {
                addr,
                first_finished,
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn first_request_finished(&self) -> bool {
            self.first_finished.load(Ordering::SeqCst)
        }
    }

    #[test]
    fn sse_handler_cancel_closes_peer_before_returning() {
        let (peer_closed_tx, peer_closed_rx) = mpsc::channel();
        let server = OneShotSseServer::start(move |stream| {
            let _ = read_http_request(stream);
            stream
                .set_read_timeout(Some(Duration::from_millis(50)))
                .expect("set peer-close timeout");
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut byte = [0_u8; 1];
            loop {
                match stream.read(&mut byte) {
                    Ok(0) => {
                        let _ = peer_closed_tx.send(true);
                        return;
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => {
                        let _ = peer_closed_tx.send(true);
                        return;
                    }
                }
                if Instant::now() >= deadline {
                    let _ = peer_closed_tx.send(false);
                    return;
                }
            }
        });
        let config = McpServerConfig {
            name: "cancel_peer_sse".to_string(),
            transport: McpTransportKind::Sse,
            command: None,
            args: Vec::new(),
            url: Some(server.url()),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(5000),
            tool_timeout_ms: Some(5000),
            ..Default::default()
        };
        let transport = StreamableHttpTransport::new(&config, no_auth(&config))
            .expect("connect cancellable SSE MCP");
        let started = Instant::now();

        let error = transport
            .call_tool_with_elicitation_handler_or_cancel(
                "wait",
                Value::Object(Default::default()),
                None,
                &|| started.elapsed() >= Duration::from_millis(100),
            )
            .expect_err("SSE tool call should be cancelled");

        assert_eq!(error, "MCP tool call cancelled");
        assert!(
            peer_closed_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("server should observe cancellation peer close"),
            "cancelled SSE request remained connected after the call returned"
        );
    }

    /// A server that streams progress faster than the reader's 25 ms wait
    /// for a chunk never lets that wait run out, which is where the reader
    /// looked for a cancel. It looks after each chunk too, so a cancel stops
    /// the call mid-stream, well before the stream would end.
    #[test]
    fn a_cancel_stops_a_call_whose_event_stream_keeps_coming() {
        const STREAM_FOR: Duration = Duration::from_secs(5);
        const CANCEL_AFTER: Duration = Duration::from_millis(100);
        let server = OneShotSseServer::start(|stream| {
            let _ = read_http_request(stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            let progress = concat!(
                "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",",
                "\"params\":{\"progressToken\":1,\"progress\":1}}\n\n",
            );
            // An event every 5 ms, until the stream ends or the client hangs up.
            let ends = Instant::now() + STREAM_FOR;
            while Instant::now() < ends
                && stream
                    .write_all(progress.as_bytes())
                    .and_then(|()| stream.flush())
                    .is_ok()
            {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let config = McpServerConfig {
            name: "streaming".to_string(),
            transport: McpTransportKind::Http,
            url: Some(server.url()),
            startup_timeout_ms: Some(10_000),
            tool_timeout_ms: Some(10_000),
            ..Default::default()
        };
        let transport =
            StreamableHttpTransport::new(&config, no_auth(&config)).expect("an HTTP transport");
        let started = Instant::now();

        let error = transport
            .call_tool_with_elicitation_handler_or_cancel("progress", json!({}), None, &|| {
                started.elapsed() >= CANCEL_AFTER
            })
            .expect_err("the call is cancelled");
        let returned_after = started.elapsed();

        assert_eq!(error, "MCP tool call cancelled");
        assert!(
            returned_after < CANCEL_AFTER + Duration::from_millis(150),
            "the call returned {returned_after:?} after it began, cancelled after \
             {CANCEL_AFTER:?}, with a stream that lasts {STREAM_FOR:?}"
        );
    }

    /// The same for a JSON body that keeps coming: it is read whole, so a
    /// cancel must not wait for its end either.
    #[test]
    fn a_cancel_stops_a_call_whose_json_body_keeps_coming() {
        const STREAM_FOR: Duration = Duration::from_secs(5);
        const CANCEL_AFTER: Duration = Duration::from_millis(100);
        let server = OneShotSseServer::start(|stream| {
            let _ = read_http_request(stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
            );
            // Whitespace every 5 ms, until the body ends or the client hangs up.
            let ends = Instant::now() + STREAM_FOR;
            while Instant::now() < ends
                && stream
                    .write_all(b"    ")
                    .and_then(|()| stream.flush())
                    .is_ok()
            {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let config = McpServerConfig {
            name: "streaming".to_string(),
            transport: McpTransportKind::Http,
            url: Some(server.url()),
            startup_timeout_ms: Some(10_000),
            tool_timeout_ms: Some(10_000),
            ..Default::default()
        };
        let transport =
            StreamableHttpTransport::new(&config, no_auth(&config)).expect("an HTTP transport");
        let started = Instant::now();

        let error = transport
            .call_tool_with_elicitation_handler_or_cancel("slow", json!({}), None, &|| {
                started.elapsed() >= CANCEL_AFTER
            })
            .expect_err("the call is cancelled");
        let returned_after = started.elapsed();

        assert_eq!(error, "MCP tool call cancelled");
        assert!(
            returned_after < CANCEL_AFTER + Duration::from_millis(150),
            "the call returned {returned_after:?} after it began, cancelled after \
             {CANCEL_AFTER:?}, with a body that lasts {STREAM_FOR:?}"
        );
    }

    #[test]
    fn sse_response_body_is_bounded() {
        // A JSON body is read whole; an event stream as its events come.
        for content_type in ["application/json", "text/event-stream"] {
            let server = OneShotSseServer::start(move |stream| {
                let _ = read_http_request(stream);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\nconnection: close\r\n\r\n"
                );
                let _ = stream.write_all(&vec![b'x'; MAX_SSE_RESPONSE_BYTES + 1]);
            });

            let error = request_sse_with_client(
                &crate::http::blocking_client().expect("an HTTP client"),
                "oversized",
                &SseRequestContext {
                    endpoint: server.url(),
                    headers: HeaderMap::new(),
                    id: 1,
                    method: "tools/list".to_string(),
                    timeout: Duration::from_secs(2),
                },
                json!({}),
            )
            .expect_err("oversized SSE response must be rejected")
            .into_message();

            assert!(
                error.contains("exceeded maximum body size"),
                "unexpected oversized {content_type} response error: {error}"
            );
        }
    }

    /// What one `tools/list` (read by the blocking reader) and one
    /// `tools/call` (read by the async one) come to, each answered by an event
    /// stream that carries `writes`, one write after the other.
    fn both_stream_readers(writes: &[&[u8]]) -> [Result<Value, String>; 2] {
        ["tools/list", "tools/call"].map(|method| {
            let writes = writes.iter().map(|write| write.to_vec()).collect::<Vec<_>>();
            let server = OneShotSseServer::start(move |stream| {
                let _ = read_http_request(stream);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
                );
                for write in writes {
                    let _ = stream.write_all(&write);
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            let config = McpServerConfig {
                name: "unreadable".to_string(),
                transport: McpTransportKind::Http,
                url: Some(server.url()),
                startup_timeout_ms: Some(2_000),
                tool_timeout_ms: Some(2_000),
                ..Default::default()
            };
            let transport =
                StreamableHttpTransport::new(&config, no_auth(&config)).expect("an HTTP transport");
            if method == "tools/list" {
                transport.list_tools(None)
            } else {
                transport.call_tool("t", json!({}))
            }
        })
    }

    #[test]
    fn a_response_followed_by_an_unreadable_line_in_the_same_read_still_arrives() {
        let response = br#"data: {"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let write = [&response[..], b"\n\ndata: \xff\n\n"].concat();

        for result in both_stream_readers(&[&write]) {
            assert_eq!(result, Ok(json!({"ok": true})));
        }
    }

    #[test]
    fn an_unreadable_event_before_the_response_ends_the_request_wherever_the_reads_are_cut() {
        let notification =
            br#"data: {"jsonrpc":"2.0","method":"notifications/message","params":{}}"#;
        let response = br#"data: {"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let unreadable: &[u8] = b"data: \xff\n\n";
        let notified = [&notification[..], b"\n\n"].concat();
        let answered = [&response[..], b"\n\n"].concat();
        let notified_then_unreadable = [&notified[..], unreadable].concat();
        let everything = [&notified[..], unreadable, &answered[..]].concat();
        let cases: [(&str, Vec<&[u8]>); 3] = [
            ("all in one write", vec![&everything]),
            (
                "the response in a write of its own",
                vec![&notified_then_unreadable, &answered],
            ),
            (
                "each event in a write of its own",
                vec![&notified, unreadable, &answered],
            ),
        ];

        for (cut, writes) in cases {
            for result in both_stream_readers(&writes) {
                let error = result.expect_err(cut);
                assert!(error.to_lowercase().contains("utf-8"), "{cut}: {error}");
            }
        }
    }

    #[test]
    fn a_blocking_sse_read_ends_at_the_matching_response() {
        let (release, released) = mpsc::channel::<()>();
        let server = OneShotSseServer::start(move |stream| {
            let _ = read_http_request(stream);
            let _ = stream.write_all(
                concat!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n",
                    "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\",\"data\":\"working\"}}\n\n",
                    "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n",
                )
                .as_bytes(),
            );
            let _ = stream.flush();
            // The stream stays open until the test is done.
            let _ = released.recv_timeout(FIXTURE_WAIT);
        });
        let config = McpServerConfig {
            name: "held".to_string(),
            transport: McpTransportKind::Http,
            url: Some(server.url()),
            startup_timeout_ms: Some(10_000),
            ..Default::default()
        };
        let transport =
            StreamableHttpTransport::new(&config, no_auth(&config)).expect("an HTTP transport");
        let started = Instant::now();

        let tools = transport.list_tools(None);

        let elapsed = started.elapsed();
        drop(release);
        assert_eq!(tools, Ok(json!({"tools": []})));
        assert!(
            elapsed < Duration::from_secs(1),
            "the read waited {elapsed:?} for the stream to end"
        );
    }

    #[test]
    fn sse_initialized_notification_uses_startup_timeout() {
        let server = SlowSseServer::start_with_stalling_notification();
        let transport = connect(&McpServerConfig {
            name: "slow_notify_sse".to_string(),
            transport: McpTransportKind::Sse,
            command: None,
            args: Vec::new(),
            url: Some(server.url()),
            env: Default::default(),
            headers: Default::default(),
            disabled: false,
            capabilities: Default::default(),
            startup_timeout_ms: Some(100),
            tool_timeout_ms: Some(100),
            ..Default::default()
        })
        .expect("connect SSE MCP");

        let started = Instant::now();
        let error = transport
            .initialize()
            .expect_err("stalled initialized notification must time out");

        assert!(started.elapsed() < Duration::from_millis(750));
        assert!(
            error.contains("notify 'notifications/initialized' timed out after 100ms"),
            "unexpected notification timeout: {error}"
        );
    }

    struct SlowSseServer {
        addr: std::net::SocketAddr,
    }

    impl SlowSseServer {
        fn start() -> Self {
            Self::start_with_behavior(false)
        }

        fn start_with_stalling_notification() -> Self {
            Self::start_with_behavior(true)
        }

        fn start_with_behavior(stall_notification: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind SSE fixture");
            let addr = listener.local_addr().expect("SSE fixture addr");
            let listener = Arc::new(listener);
            let acceptor = Arc::clone(&listener);
            std::thread::spawn(move || {
                for stream in acceptor.incoming() {
                    match stream {
                        Ok(mut stream) => {
                            handle_sse_fixture_request(&mut stream, stall_notification)
                        }
                        Err(_) => break,
                    }
                }
            });
            Self { addr }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    struct OneShotSseServer {
        addr: std::net::SocketAddr,
    }

    impl OneShotSseServer {
        fn start(handler: impl FnOnce(&mut TcpStream) + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind SSE fixture");
            let addr = listener.local_addr().expect("SSE fixture addr");
            std::thread::spawn(move || {
                if let Ok(mut stream) = listener.accept().map(|(stream, _)| stream) {
                    handler(&mut stream);
                }
            });
            Self { addr }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum SseWireElicitationMode {
        Decline,
        MalformedParams,
        StallPost,
    }

    #[cfg(unix)]
    enum SseWireFixtureObservation {
        TerminalResponse(Value),
        PostPeerClosed(bool),
    }

    #[cfg(unix)]
    fn start_sse_elicitation_wire_fixture(
        mode: SseWireElicitationMode,
    ) -> (String, std::thread::JoinHandle<SseWireFixtureObservation>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind wire SSE fixture");
        listener
            .set_nonblocking(true)
            .expect("set wire SSE fixture nonblocking");
        let address = listener.local_addr().expect("wire SSE fixture address");
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut first = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "wire fixture did not receive call"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept wire SSE call: {error}"),
                }
            };
            first
                .set_nonblocking(false)
                .expect("set wire SSE call blocking");
            let request = read_http_request(&mut first);
            assert!(request.contains(r#""method":"tools/call""#));
            first
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .expect("write wire SSE headers");
            let event = match mode {
                SseWireElicitationMode::Decline => json!({
                    "jsonrpc": "2.0",
                    "id": "prompt-decline",
                    "method": "elicitation/create",
                    "params": {"message": "Authorize"},
                }),
                SseWireElicitationMode::MalformedParams => json!({
                    "jsonrpc": "2.0",
                    "id": "prompt-malformed",
                    "method": "elicitation/create",
                    "params": null,
                }),
                SseWireElicitationMode::StallPost => json!({
                    "jsonrpc": "2.0",
                    "id": "prompt-cancel",
                    "method": "elicitation/create",
                    "params": {"message": "Authorize"},
                }),
            };
            first
                .write_all(format!("data: {event}\n\n").as_bytes())
                .expect("write wire elicitation event");
            first.flush().expect("flush wire elicitation event");

            let mut response = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "wire fixture did not receive POST"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("accept wire SSE POST: {error}"),
                }
            };
            response
                .set_nonblocking(false)
                .expect("set wire SSE POST blocking");
            let response_request = read_http_request(&mut response);
            let body = response_request
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .unwrap_or_default();
            let body = serde_json::from_str::<Value>(body).expect("parse wire elicitation body");
            assert_eq!(body["jsonrpc"], "2.0");
            match mode {
                SseWireElicitationMode::Decline => {
                    assert_eq!(body["id"], "prompt-decline");
                    assert_eq!(body["result"]["action"], "decline");
                    write_json_response(
                        &mut response,
                        r#"{"jsonrpc":"2.0","id":"prompt-decline","result":{}}"#,
                    );
                    first
                        .write_all(
                            br#"data: {"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"declined"}],"isError":false}}

"#,
                        )
                        .expect("write decline terminal event");
                    first.flush().expect("flush decline terminal event");
                    SseWireFixtureObservation::TerminalResponse(body)
                }
                SseWireElicitationMode::MalformedParams => {
                    assert_eq!(body["id"], "prompt-malformed");
                    assert_eq!(body["error"]["code"], -32602);
                    write_json_response(
                        &mut response,
                        r#"{"jsonrpc":"2.0","id":"prompt-malformed","result":{}}"#,
                    );
                    first
                        .write_all(
                            br#"data: {"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"malformed declined"}],"isError":false}}

"#,
                        )
                        .expect("write malformed terminal event");
                    first.flush().expect("flush malformed terminal event");
                    SseWireFixtureObservation::TerminalResponse(body)
                }
                SseWireElicitationMode::StallPost => {
                    assert_eq!(body["id"], "prompt-cancel");
                    assert_eq!(body["result"]["action"], "accept");
                    response
                        .set_read_timeout(Some(Duration::from_millis(50)))
                        .expect("set stalled POST read timeout");
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let mut byte = [0u8; 1];
                    let peer_closed = loop {
                        match response.read(&mut byte) {
                            Ok(0) => break true,
                            Ok(_) => {}
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) => {}
                            Err(_) => break true,
                        }
                        if Instant::now() >= deadline {
                            break false;
                        }
                    };
                    SseWireFixtureObservation::PostPeerClosed(peer_closed)
                }
            }
        });
        (format!("http://{address}"), server)
    }

    fn handle_sse_fixture_request(stream: &mut TcpStream, stall_notification: bool) {
        let request = read_http_request(stream);
        if stall_notification && request.contains(r#""method":"notifications/initialized""#) {
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
        if request.contains(r#""method":"tools/call""#) {
            std::thread::sleep(Duration::from_secs(5));
            write_json_response(
                stream,
                r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"too late"}],"isError":false}}"#,
            );
            return;
        }
        if request.contains(r#""method":"tools/list""#) {
            write_json_response(
                stream,
                r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"wait","description":"waits","inputSchema":{"type":"object","properties":{},"required":[]}}]}}"#,
            );
            return;
        }
        if request.contains(r#""method":"initialize""#) {
            write_json_response(
                stream,
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"slow_sse","version":"1"}}}"#,
            );
            return;
        }
        write_json_response(stream, r#"{"jsonrpc":"2.0","result":{}}"#);
    }

    fn read_http_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 512];
        loop {
            let read = stream.read(&mut chunk).expect("read request");
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let request = String::from_utf8_lossy(&buffer);
            if let Some(header_end) = request.find("\r\n\r\n") {
                let content_length = request
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buffer.len() >= header_end + 4 + content_length {
                    return request.into_owned();
                }
            }
        }
        String::from_utf8_lossy(&buffer).into_owned()
    }

    fn write_json_response(stream: &mut TcpStream, body: &str) {
        write_bytes_response(stream, body.as_bytes());
    }

    fn write_bytes_response(stream: &mut TcpStream, body: &[u8]) {
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write response");
        let _ = stream.write_all(body);
    }

    #[test]
    fn http_requests_accept_json_and_event_streams() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior::default());
        for accept in ["*/*", "application/json", "text/event-stream"] {
            let status = crate::http::blocking_client()
                .expect("an HTTP client")
                .post(server.url())
                .header("accept", accept)
                .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
                .send()
                .expect("probe the streamable HTTP fixture")
                .status();
            assert_eq!(status, 406, "the fixture must turn away Accept: {accept}");
        }
        let probes = server.requests().len();
        let transport =
            connect(&streamable_http_config("accepting", &server)).expect("connect HTTP MCP");

        transport
            .initialize()
            .expect("initialize with both response types accepted");
        transport.list_tools(None).expect("list tools");
        transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect("call a tool");

        let requests = server.requests().split_off(probes);
        assert_eq!(
            requests
                .iter()
                .map(|request| request.rpc_method().unwrap_or_default())
                .collect::<Vec<_>>(),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "tools/call"
            ]
        );
        for request in &requests {
            assert_eq!(
                request.header_values("accept"),
                ["application/json, text/event-stream"],
                "{:?} did not accept both response types",
                request.rpc_method()
            );
        }
    }

    #[test]
    fn http_session_id_is_sent_after_initialize() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1"],
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("sessions", &server)).expect("connect HTTP MCP");

        transport.initialize().expect("initialize");
        transport
            .list_tools(None)
            .expect("list tools in the session");
        transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect("call a tool in the session");

        assert_eq!(
            server.session_trail(),
            [
                "initialize",
                "notifications/initialized s1",
                "tools/list s1",
                "tools/call s1"
            ]
        );
    }

    #[test]
    fn http_elicitation_replies_carry_the_session() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            protocol_version: "2025-03-26",
            sessions: vec!["s1"],
            elicit: true,
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("eliciting", &server)).expect("connect HTTP MCP");
        transport.initialize().expect("initialize");
        let handler =
            RecordingElicitationHandler::new(McpElicitationResponse::accept(json!({"ok": true})));

        let result = transport
            .call_tool_with_elicitation_handler("echo", json!({}), Some(&handler))
            .expect("tool result after the elicitation");

        assert_eq!(result["content"][0]["text"], "accept");
        let reply = server
            .requests()
            .into_iter()
            .find(|request| request.body["id"] == "prompt-1")
            .expect("the elicitation reply reached the server");
        assert_eq!(
            reply.header("accept"),
            Some("application/json, text/event-stream")
        );
        assert_eq!(reply.header("mcp-session-id"), Some("s1"));
        assert_eq!(reply.header("mcp-protocol-version"), Some("2025-03-26"));
    }

    /// Makes each kind of request a streamable HTTP server may answer with
    /// an event stream, to a server that first sends a request of its own
    /// with `method` in each: `initialize` and `tools/list` are read on the
    /// calling thread, and a tool call and a resource listing that can be
    /// cancelled on a thread of their own. Each goes through. Returns the
    /// body of each answer the server got, in order.
    fn answers_to_server_requests(method: &'static str) -> Vec<Value> {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1"],
            asks_first: Some(method),
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("asked", &server)).expect("connect HTTP MCP");

        transport
            .initialize()
            .unwrap_or_else(|error| panic!("initialize after {method}: {error}"));
        transport
            .list_tools(None)
            .unwrap_or_else(|error| panic!("tools/list after {method}: {error}"));
        let called = transport
            .call_tool("echo", json!({"text": "hi"}))
            .unwrap_or_else(|error| panic!("tools/call after {method}: {error}"));
        let resources = transport
            .list_resources_or_cancel(None, &|| false)
            .unwrap_or_else(|error| panic!("resources/list after {method}: {error}"));

        assert_eq!(called["content"][0]["text"], "hi");
        assert_eq!(resources, json!({"resources": []}));
        let answers = answers_to_the_server(&server);
        // Even the answer to the request in the `initialize` response goes
        // to the session that response started.
        for answer in &answers {
            assert_eq!(answer.header("mcp-session-id"), Some("s1"), "{answer:?}");
        }
        answers.into_iter().map(|answer| answer.body).collect()
    }

    /// What the client sent the fixture in answer to its requests.
    fn answers_to_the_server(server: &HttpFixture) -> Vec<HttpExchange> {
        server
            .requests()
            .into_iter()
            .filter(|request| {
                request.body["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("ask-"))
                    && request.rpc_method().is_none()
            })
            .collect()
    }

    /// The answers [`answers_to_server_requests`] expects, `answer` for each
    /// of its four requests, whose ids are 1 to 4.
    fn answers_for_each_request(answer: impl Fn(String) -> Value) -> Vec<Value> {
        (1..=4).map(|id| answer(format!("ask-{id}"))).collect()
    }

    #[test]
    fn http_answers_a_ping_inside_a_response_stream() {
        assert_eq!(
            answers_to_server_requests("ping"),
            answers_for_each_request(|id| json!({"jsonrpc": "2.0", "id": id, "result": {}}))
        );
    }

    #[test]
    fn http_answers_an_unknown_server_request_with_method_not_found() {
        assert_eq!(
            answers_to_server_requests("roots/list"),
            answers_for_each_request(|id| json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found"}
            }))
        );
    }

    #[test]
    fn http_declines_a_question_when_no_one_can_answer_it() {
        // Only a tool call can have someone to ask, and this one has not.
        assert_eq!(
            answers_to_server_requests("elicitation/create"),
            answers_for_each_request(|id| json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"action": "decline"}
            }))
        );
    }

    #[test]
    fn a_refused_answer_to_a_ping_does_not_fail_the_request() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            asks_first: Some("ping"),
            refuses_replies: true,
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("refusing", &server)).expect("connect HTTP MCP");

        // The server turns away each answer to its ping, and then answers
        // the request all the same.
        transport.initialize().expect("initialize");
        transport.list_tools(None).expect("tools/list");
        let called = transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect("the tool call");
        let resources = transport
            .list_resources_or_cancel(None, &|| false)
            .expect("resources/list");

        assert_eq!(called["content"][0]["text"], "hi");
        assert_eq!(resources, json!({"resources": []}));
        assert_eq!(answers_to_the_server(&server).len(), 4);
    }

    #[test]
    fn a_refused_answer_to_a_question_fails_the_request() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            asks_first: Some("elicitation/create"),
            refuses_replies: true,
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("refusing", &server)).expect("connect HTTP MCP");

        // The server waits for the answer, which did not reach it.
        let error = transport
            .initialize()
            .expect_err("the answer to the question was turned away");

        assert_eq!(
            error,
            "failed to write MCP SSE response: server returned 500 Internal Server Error"
        );
    }

    #[test]
    fn http_requests_carry_the_negotiated_protocol_version() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            protocol_version: "2025-03-26",
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("versioned", &server)).expect("connect HTTP MCP");

        let initialized = transport.initialize().expect("initialize");
        transport.list_tools(None).expect("list tools");
        transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect("call a tool");

        assert_eq!(initialized["protocolVersion"], "2025-03-26");
        let requests = server.requests();
        assert_eq!(requests[0].rpc_method(), Some("initialize"));
        assert_eq!(requests[0].body["params"]["protocolVersion"], "2025-06-18");
        assert_eq!(requests[0].header("mcp-protocol-version"), None);
        assert_eq!(
            requests[1..]
                .iter()
                .map(|request| (request.rpc_method(), request.header("mcp-protocol-version")))
                .collect::<Vec<_>>(),
            [
                (Some("notifications/initialized"), Some("2025-03-26")),
                (Some("tools/list"), Some("2025-03-26")),
                (Some("tools/call"), Some("2025-03-26")),
            ]
        );
    }

    #[test]
    fn http_notifications_accept_202() {
        for status in [202, 200] {
            let server = StreamableHttpServer::start(StreamableHttpBehavior {
                notification_status: status,
                ..Default::default()
            });
            let transport =
                connect(&streamable_http_config("notified", &server)).expect("connect HTTP MCP");

            transport.initialize().unwrap_or_else(|error| {
                panic!("a notification answered with {status} failed initialize: {error}")
            });

            assert_eq!(server.requests_for("notifications/initialized").len(), 1);
        }

        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            notification_status: 400,
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("refusing", &server)).expect("connect HTTP MCP");
        let error = transport
            .initialize()
            .expect_err("a refused notification must fail initialize");
        assert_eq!(
            error,
            "MCP SSE notify 'notifications/initialized' failed with 400 Bad Request"
        );
    }

    #[test]
    fn an_expired_http_session_is_reinitialized_once() {
        // The server ends session s1 as soon as it starts. A tool call returns
        // to the caller after renewal, while a tool listing retries once.
        let (server, transport) = expiring_http_session(vec!["s1"]);
        let error = transport
            .call_tool("echo", json!({"text": "again"}))
            .unwrap_err();
        assert!(error.contains("submit the tool call again"), "{error}");
        assert_eq!(
            server.session_trail(),
            [
                "initialize",
                "notifications/initialized s1",
                "tools/call s1",
                "initialize",
                "notifications/initialized s2",
            ]
        );

        assert!(
            server
                .requests_for("initialize")
                .iter()
                .all(|request| request.header("mcp-protocol-version").is_none()),
            "a new session starts without a protocol version header"
        );

        let (server, transport) = expiring_http_session(vec!["s1"]);
        let tools = transport
            .list_tools(None)
            .expect("tool list in the new session");
        assert_eq!(tools["tools"][0]["name"], "echo");
        assert_eq!(
            server.session_trail(),
            [
                "initialize",
                "notifications/initialized s1",
                "tools/list s1",
                "initialize",
                "notifications/initialized s2",
                "tools/list s2"
            ]
        );

        // Ended again straight away: one retry, then an error naming the server.
        let (server, transport) = expiring_http_session(vec!["s1", "s2"]);
        let error = transport
            .list_tools(None)
            .expect_err("a second 404 must fail the listing");
        assert!(
            error.contains("MCP server 'expiring'") && error.contains("404 Not Found"),
            "unexpected error: {error}"
        );
        assert_eq!(server.requests_for("initialize").len(), 2);
        assert_eq!(server.requests_for("tools/list").len(), 2);
    }

    #[test]
    fn eager_tools_refresh_when_http_renews_a_session() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1", "s2"],
            renew_tools_on_call: true,
            ..Default::default()
        });
        let registry = crate::initialize_registry(&[streamable_http_config("docs", &server)], None);
        assert!(registry.wait_for_startup(&|| false));
        let echo = registry.resolve_agent_tool("mcp__docs__echo").unwrap();
        let error = registry.call_tool(&echo, json!({})).unwrap_err();
        assert!(error.contains("submit the tool call again"), "{error}");
        assert_eq!(server.requests_for("tools/call").len(), 1);
        assert!(registry.resolve_agent_tool("mcp__docs__echo").is_none());
        let search = registry.resolve_agent_tool("mcp__docs__search").unwrap();
        assert!(
            registry
                .call_tool(&search, json!({"text":"new request"}))
                .is_ok()
        );
        assert!(
            server
                .session_trail()
                .ends_with(&["tools/list s2".into(), "tools/call s2".into()])
        );
    }

    #[test]
    fn on_demand_tools_refresh_when_http_renews_a_session() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1", "s2"],
            renew_tools_on_call: true,
            ..Default::default()
        });
        let mut config = streamable_http_config("docs", &server);
        config.tool_loading = orca_core::mcp_types::McpToolLoading::OnDemand;
        let registry = crate::initialize_registry(&[config], None);
        assert!(registry.wait_for_startup(&|| false));
        registry.load_tools("docs", &["echo".into()]).unwrap();
        let echo = registry.resolve_agent_tool("mcp__docs__echo").unwrap();
        let error = registry
            .call_tool(&echo, json!({"text":"test"}))
            .unwrap_err();
        assert!(error.contains("submit the tool call again"), "{error}");
        assert_eq!(server.requests_for("tools/call").len(), 1);
        assert!(registry.call_tool(&echo, json!({})).is_err());
        assert_eq!(server.requests_for("tools/call").len(), 1);
        assert_eq!(
            registry
                .tools()
                .into_iter()
                .map(|tool| tool.name)
                .collect::<Vec<_>>(),
            ["search"]
        );
        assert!(registry.resolve_agent_tool("mcp__docs__echo").is_none());
        assert!(registry.resolve_agent_tool("mcp__docs__search").is_none());
        registry.load_tools("docs", &["search".into()]).unwrap();
        let search = registry.resolve_agent_tool("mcp__docs__search").unwrap();
        registry
            .call_tool(&search, json!({"text":"new request"}))
            .unwrap();
        assert!(
            server
                .session_trail()
                .ends_with(&["tools/list s2".into(), "tools/call s2".into()])
        );
    }

    #[test]
    fn json_and_event_stream_responses_both_work() {
        for event_stream in [false, true] {
            let server = StreamableHttpServer::start(StreamableHttpBehavior {
                sessions: vec!["s1"],
                event_stream,
                ..Default::default()
            });
            let transport =
                connect(&streamable_http_config("formats", &server)).expect("connect HTTP MCP");
            let format = if event_stream { "event stream" } else { "JSON" };

            let initialized = transport
                .initialize()
                .unwrap_or_else(|error| panic!("initialize over {format}: {error}"));
            let tools = transport
                .list_tools(None)
                .unwrap_or_else(|error| panic!("tools/list over {format}: {error}"));
            let called = transport
                .call_tool("echo", json!({"text": "hi"}))
                .unwrap_or_else(|error| panic!("tools/call over {format}: {error}"));
            let resources = transport
                .list_resources_or_cancel(None, &|| false)
                .unwrap_or_else(|error| panic!("resources/list over {format}: {error}"));

            assert_eq!(initialized["serverInfo"]["name"], "fixture", "{format}");
            assert_eq!(tools["tools"][0]["name"], "echo", "{format}");
            assert_eq!(called["content"][0]["text"], "hi", "{format}");
            assert_eq!(resources, json!({"resources": []}), "{format}");
        }
    }

    #[test]
    fn an_unsupported_protocol_version_is_reported() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            protocol_version: "1999-01-01",
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("future", &server)).expect("connect HTTP MCP");

        let error = transport
            .initialize()
            .expect_err("an unsupported protocol version must fail initialize");

        assert_eq!(
            error,
            "MCP server 'future' requires protocol version 1999-01-01, which Orca does not support"
        );
        assert!(
            server.requests_for("notifications/initialized").is_empty(),
            "Orca went on with a protocol version it does not speak"
        );
    }

    #[test]
    fn dropping_an_http_transport_ends_its_session() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1"],
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("closing", &server)).expect("connect HTTP MCP");
        transport.initialize().expect("initialize");

        drop(transport);

        let delete = server
            .wait_for_request(|request| request.method == "DELETE")
            .expect("dropping the transport ends the session");
        assert_eq!(delete.header("mcp-session-id"), Some("s1"));
        assert_eq!(delete.header("mcp-protocol-version"), Some("2025-06-18"));
    }

    #[test]
    fn http_requests_carry_the_configured_headers() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1"],
            ..Default::default()
        });
        let mut config = streamable_http_config("configured", &server);
        config.headers = HashMap::from([
            ("X-Api-Key".to_string(), "k1".to_string()),
            // The transport sets the protocol headers itself.
            ("Accept".to_string(), "text/plain".to_string()),
            ("Mcp-Session-Id".to_string(), "stale".to_string()),
            ("MCP-Protocol-Version".to_string(), "2024-11-05".to_string()),
        ]);
        let transport = connect(&config).expect("connect HTTP MCP");

        transport.initialize().expect("initialize");
        transport.list_tools(None).expect("list tools");

        assert_eq!(
            server.session_trail(),
            [
                "initialize",
                "notifications/initialized s1",
                "tools/list s1"
            ]
        );
        let requests = server.requests();
        for request in &requests {
            assert_eq!(request.header("x-api-key"), Some("k1"));
            assert_eq!(
                request.header_values("accept"),
                ["application/json, text/event-stream"]
            );
        }
        assert_eq!(requests[0].header("mcp-protocol-version"), None);
        assert_eq!(
            requests[2].header_values("mcp-protocol-version"),
            ["2025-06-18"]
        );
    }

    #[test]
    fn invalid_http_headers_are_reported_without_their_values() {
        let mut config = McpServerConfig {
            name: "misconfigured".to_string(),
            transport: McpTransportKind::Http,
            url: Some("http://127.0.0.1:9".to_string()),
            ..Default::default()
        };
        config.headers = HashMap::from([("Bad Name".to_string(), "secret-1".to_string())]);
        let Err(error) = connect(&config) else {
            panic!("an invalid header name must fail to connect");
        };
        assert_eq!(
            error,
            "MCP server 'misconfigured' has an invalid header name 'Bad Name'"
        );

        config.headers = HashMap::from([("Authorization".to_string(), "secret-2\n".to_string())]);
        let Err(error) = connect(&config) else {
            panic!("an invalid header value must fail to connect");
        };
        assert_eq!(
            error,
            "MCP server 'misconfigured' has an invalid value for header 'Authorization'"
        );
    }

    #[test]
    fn legacy_sse_skips_only_an_unreadable_event() {
        // Each answer comes in the same write as an event that has a line
        // that is not UTF-8. That event is skipped; the answer still arrives.
        let server = LegacySseServer::start(LegacySseBehavior {
            unreadable_before_answers: true,
            ..LegacySseBehavior::default()
        });
        let transport =
            legacy_sse(&legacy_sse_config("legacy", &server)).expect("open the event stream");

        let initialized = transport
            .initialize()
            .expect("initialize over the event stream");
        let tools = transport
            .list_tools(None)
            .expect("tools/list over the event stream");

        assert_eq!(initialized["serverInfo"]["name"], "legacy");
        assert_eq!(tools["tools"][0]["name"], "echo");
    }

    #[test]
    fn legacy_sse_reads_responses_from_the_event_stream() {
        let server = LegacySseServer::start(LegacySseBehavior::default());
        let mut config = legacy_sse_config("legacy", &server);
        config.headers = HashMap::from([("X-Api-Key".to_string(), "k1".to_string())]);
        let transport = legacy_sse(&config).expect("open the event stream");

        let initialized = transport
            .initialize()
            .expect("initialize over the event stream");
        let tools = transport
            .list_tools(None)
            .expect("tools/list over the event stream");
        let called = transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect("tools/call over the event stream");

        assert_eq!(initialized["serverInfo"]["name"], "legacy");
        assert_eq!(tools["tools"][0]["name"], "echo");
        assert_eq!(called["content"][0]["text"], "hi");
        assert_eq!(
            server.trail(),
            [
                "GET /sse",
                "POST /messages?sessionId=legacy-1 initialize",
                "POST /messages?sessionId=legacy-1 notifications/initialized",
                "POST /messages?sessionId=legacy-1 tools/list",
                "POST /messages?sessionId=legacy-1 tools/call",
            ]
        );
        let requests = server.requests();
        assert_eq!(requests[0].header_values("accept"), ["text/event-stream"]);
        assert_eq!(requests[1].body["params"]["protocolVersion"], "2025-06-18");
        for request in &requests {
            // Legacy SSE has no session or protocol version header.
            assert_eq!(request.header("x-api-key"), Some("k1"), "{}", request.path);
            assert_eq!(request.header("mcp-session-id"), None, "{}", request.path);
            assert_eq!(
                request.header("mcp-protocol-version"),
                None,
                "{}",
                request.path
            );
        }
    }

    #[test]
    fn legacy_sse_rejects_a_cross_origin_endpoint() {
        // Another scheme, another host, and another port.
        for endpoint in [
            "https://127.0.0.1:{port}/messages",
            "http://localhost:{port}/messages",
            "http://127.0.0.1:1/messages",
        ] {
            let server = LegacySseServer::start(LegacySseBehavior {
                endpoint,
                ..Default::default()
            });
            let sent = endpoint.replace("{port}", &server.addr.port().to_string());

            let Err(error) = legacy_sse(&legacy_sse_config("elsewhere", &server)) else {
                panic!("an endpoint on another origin was accepted: {sent}");
            };

            assert_eq!(
                error,
                format!("MCP server 'elsewhere' sent an endpoint on another origin: {sent}")
            );
            assert_eq!(
                server.trail(),
                ["GET /sse"],
                "Orca sent a message to {sent}"
            );
        }
    }

    #[test]
    fn legacy_sse_answers_elicitation_requests_over_post() {
        let server = LegacySseServer::start(LegacySseBehavior {
            elicit: true,
            elicit_unprompted: true,
            ..Default::default()
        });
        let transport =
            legacy_sse(&legacy_sse_config("asking", &server)).expect("open the event stream");

        // A question that comes while no request is waiting is turned down.
        let unprompted = server
            .wait_for_request(|request| request.body["id"] == "unprompted-1")
            .expect("the unprompted question was answered");
        assert_eq!(unprompted.path, "/messages?sessionId=legacy-1");
        assert_eq!(unprompted.body["error"]["code"], -32601);

        transport.initialize().expect("initialize");
        let handler =
            RecordingElicitationHandler::new(McpElicitationResponse::accept(json!({"ok": true})));
        let accepted = transport
            .call_tool_with_elicitation_handler("echo", json!({}), Some(&handler))
            .expect("tool result after the question was answered");
        // Without a handler there is no one to ask, so the question is turned down.
        let refused = transport
            .call_tool("echo", json!({}))
            .expect("tool result after the question was turned down");

        assert_eq!(accepted["content"][0]["text"], "accept");
        assert_eq!(handler.requests.lock().unwrap()[0].message, "Proceed?");
        let reply = server
            .requests()
            .into_iter()
            .find(|request| request.body["id"] == "prompt-1")
            .expect("the reply reached the server");
        assert_eq!(reply.path, "/messages?sessionId=legacy-1");
        assert_eq!(reply.body["result"]["content"], json!({"ok": true}));
        assert_eq!(
            refused["content"][0]["text"],
            "elicitation is not supported"
        );
    }

    /// What the legacy server got in answer to the request with `method` it
    /// sent during a tool call, which went through.
    fn legacy_answer_to_a_server_request(method: &'static str) -> HttpExchange {
        let server = LegacySseServer::start(LegacySseBehavior {
            asks_first: Some(method),
            ..Default::default()
        });
        let transport =
            legacy_sse(&legacy_sse_config("asked", &server)).expect("open the event stream");
        transport.initialize().expect("initialize");

        let called = transport
            .call_tool("echo", json!({"text": "hi"}))
            .unwrap_or_else(|error| panic!("tools/call after {method}: {error}"));

        assert_eq!(called["content"][0]["text"], "hi");
        let answer = server
            .requests()
            .into_iter()
            .find(|request| request.body["id"] == "ask-1")
            .unwrap_or_else(|| panic!("{method} was answered"));
        assert_eq!(answer.path, "/messages?sessionId=legacy-1");
        answer
    }

    #[test]
    fn legacy_sse_answers_a_ping() {
        assert_eq!(
            legacy_answer_to_a_server_request("ping").body,
            json!({"jsonrpc": "2.0", "id": "ask-1", "result": {}})
        );
    }

    #[test]
    fn legacy_sse_answers_an_unknown_server_request_with_method_not_found() {
        assert_eq!(
            legacy_answer_to_a_server_request("roots/list").body,
            json!({
                "jsonrpc": "2.0",
                "id": "ask-1",
                "error": {"code": -32601, "message": "Method not found"}
            })
        );
    }

    #[test]
    fn legacy_sse_times_out_each_request_on_its_own() {
        let server = LegacySseServer::start(LegacySseBehavior {
            unanswered: Some("tools/call"),
            ..Default::default()
        });
        let mut config = legacy_sse_config("slow", &server);
        config.tool_timeout_ms = Some(100);
        let transport = legacy_sse(&config).expect("open the event stream");
        transport.initialize().expect("initialize");

        let started = Instant::now();
        let error = transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect_err("a call that is never answered must time out");
        let elapsed = started.elapsed();

        assert_eq!(error, "MCP SSE request 'tools/call' timed out after 100ms");
        assert!(
            elapsed < Duration::from_secs(2),
            "the call took {elapsed:?}"
        );
        // The stream stays open for the next request, which has its own timeout.
        let tools = transport
            .list_tools(None)
            .expect("tools/list after the timeout");
        assert_eq!(tools["tools"][0]["name"], "echo");
    }

    #[test]
    fn legacy_sse_stops_waiting_when_cancelled() {
        let server = LegacySseServer::start(LegacySseBehavior {
            unanswered: Some("tools/call"),
            ..Default::default()
        });
        let transport =
            legacy_sse(&legacy_sse_config("cancelled", &server)).expect("open the event stream");
        transport.initialize().expect("initialize");

        let started = Instant::now();
        let error = transport
            .call_tool_with_elicitation_handler_or_cancel("echo", json!({}), None, &|| {
                started.elapsed() >= Duration::from_millis(50)
            })
            .expect_err("the call must be cancelled");
        let elapsed = started.elapsed();

        assert_eq!(error, "MCP tool call cancelled");
        assert!(
            elapsed < Duration::from_secs(2),
            "cancelling took {elapsed:?}"
        );
        let tools = transport
            .list_tools(None)
            .expect("tools/list after the cancellation");
        assert_eq!(tools["tools"][0]["name"], "echo");
    }

    #[test]
    fn dropping_a_legacy_sse_transport_stops_its_reader() {
        let server = LegacySseServer::start(LegacySseBehavior::default());
        let transport =
            legacy_sse(&legacy_sse_config("dropped", &server)).expect("open the event stream");
        transport.initialize().expect("initialize");

        // Dropping waits for the reader thread, so a reader that kept reading
        // would hold this thread until the server closed the stream.
        let (dropped, done) = mpsc::channel();
        std::thread::spawn(move || {
            drop(transport);
            let _ = dropped.send(());
        });

        done.recv_timeout(Duration::from_secs(2))
            .expect("dropping the transport stopped its reader");
    }

    #[test]
    fn sse_falls_back_to_legacy_when_post_is_not_allowed() {
        // A server that only speaks legacy SSE answers the POST with 405. The
        // spec has clients fall back on 400 and 404 as well.
        for post_status in [405, 404, 400] {
            let server = LegacySseServer::start(LegacySseBehavior {
                // An absolute endpoint on the same origin works like a relative one.
                endpoint: "http://127.0.0.1:{port}/messages?sessionId={session}",
                post_status,
                ..Default::default()
            });
            let transport =
                connect(&legacy_sse_config("fallback", &server)).expect("connect SSE MCP");

            let initialized = transport
                .initialize()
                .unwrap_or_else(|error| panic!("initialize after a {post_status}: {error}"));
            let tools = transport
                .list_tools(None)
                .unwrap_or_else(|error| panic!("tools/list after a {post_status}: {error}"));
            let called = transport
                .call_tool("echo", json!({"text": "hi"}))
                .unwrap_or_else(|error| panic!("tools/call after a {post_status}: {error}"));

            assert_eq!(initialized["serverInfo"]["name"], "legacy");
            assert_eq!(tools["tools"][0]["name"], "echo");
            assert_eq!(called["content"][0]["text"], "hi");
            assert_eq!(
                server.trail(),
                [
                    "POST /sse initialize",
                    "GET /sse",
                    "POST /messages?sessionId=legacy-1 initialize",
                    "POST /messages?sessionId=legacy-1 notifications/initialized",
                    "POST /messages?sessionId=legacy-1 tools/list",
                    "POST /messages?sessionId=legacy-1 tools/call",
                ],
                "after a {post_status}"
            );
        }
    }

    #[test]
    fn legacy_sse_sends_the_stored_token_on_its_stream_and_posts() {
        let server = LegacySseServer::start(LegacySseBehavior::default());
        let config = legacy_sse_config("legacy", &server);
        let url = config.url.clone().expect("a url");
        let home = tempfile::tempdir().expect("temp dir");
        let credentials = home.path().join("mcp-credentials.json");
        orca_core::config::mcp_credentials::save_mcp_credential(
            &credentials,
            "legacy",
            &orca_core::config::mcp_credentials::McpCredential {
                server_url: url.clone(),
                access_token: "at-1".to_string(),
                refresh_token: None,
                expires_at: None,
                token_endpoint: format!("{}/token", server.url()),
                client_id: "configured-client".to_string(),
                resource: url,
                scope: None,
            },
        )
        .expect("store a login");
        let transport =
            connect_with_credentials(&config, Some(credentials)).expect("connect SSE MCP");

        transport.initialize().expect("initialize over legacy SSE");
        transport
            .list_tools(None)
            .expect("tools/list over legacy SSE");

        assert_eq!(
            server.trail(),
            [
                "POST /sse initialize",
                "GET /sse",
                "POST /messages?sessionId=legacy-1 initialize",
                "POST /messages?sessionId=legacy-1 notifications/initialized",
                "POST /messages?sessionId=legacy-1 tools/list",
            ]
        );
        for request in server.requests() {
            assert_eq!(
                request.header_values("authorization"),
                ["Bearer at-1"],
                "{} {}",
                request.method,
                request.path
            );
        }
    }

    #[test]
    fn sse_falls_back_and_reports_both_failures_when_neither_works() {
        let server = LegacySseServer::start(LegacySseBehavior::default());
        let mut config = legacy_sse_config("nowhere", &server);
        config.url = Some(format!("{}/missing", server.url()));
        let transport = connect(&config).expect("connect SSE MCP");

        let error = transport
            .initialize()
            .expect_err("a url that answers 404 to both transports must fail");

        assert_eq!(
            error,
            "MCP server 'nowhere' could not open its SSE event stream: 404 Not Found; \
             the streamable HTTP initialize failed with 404 Not Found"
        );
        assert_eq!(server.trail(), ["POST /missing initialize", "GET /missing"]);
    }

    #[test]
    fn sse_falls_back_only_when_post_gets_400_404_or_405() {
        let server = LegacySseServer::start(LegacySseBehavior {
            post_status: 500,
            ..Default::default()
        });
        let transport = connect(&legacy_sse_config("failing", &server)).expect("connect SSE MCP");

        let error = transport
            .initialize()
            .expect_err("a 500 must fail initialize");

        assert_eq!(
            error,
            "MCP SSE request 'initialize' failed with 500 Internal Server Error"
        );
        assert_eq!(server.trail(), ["POST /sse initialize"]);
    }

    #[test]
    fn sse_keeps_using_streamable_http_when_it_works() {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1"],
            ..Default::default()
        });
        let mut config = streamable_http_config("modern", &server);
        config.transport = McpTransportKind::Sse;
        let transport = connect(&config).expect("connect SSE MCP");

        // Nothing goes out until `initialize` has picked the transport.
        assert_eq!(
            transport
                .list_tools(None)
                .expect_err("tools/list before initialize"),
            "MCP server 'modern' is not initialized"
        );
        assert!(server.requests().is_empty());

        transport.initialize().expect("initialize");
        let tools = transport.list_tools(None).expect("list tools");
        let called = transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect("call a tool");

        assert_eq!(tools["tools"][0]["name"], "echo");
        assert_eq!(called["content"][0]["text"], "hi");
        assert_eq!(
            server.session_trail(),
            [
                "initialize",
                "notifications/initialized s1",
                "tools/list s1",
                "tools/call s1"
            ]
        );
        assert!(
            server
                .requests()
                .iter()
                .all(|request| request.method == "POST"),
            "a server that speaks streamable HTTP was sent a GET"
        );
    }

    #[test]
    fn a_closed_event_stream_fails_pending_requests() {
        let server = LegacySseServer::start(LegacySseBehavior {
            close_stream_on: Some("tools/call"),
            ..Default::default()
        });
        let transport =
            legacy_sse(&legacy_sse_config("closing", &server)).expect("open the event stream");
        transport.initialize().expect("initialize");

        let error = transport
            .call_tool("echo", json!({"text": "hi"}))
            .expect_err("the stream ended before the call was answered");
        assert!(
            error.starts_with(MCP_SSE_EVENT_STREAM_CLOSED),
            "unexpected error: {error}"
        );

        // Later requests fail at once, without sending what no stream can answer.
        let later = transport
            .list_tools(None)
            .expect_err("the event stream is gone");
        assert_eq!(later, error);
        assert!(server.requests_for("tools/list").is_empty());
    }

    #[test]
    fn a_closed_event_stream_is_reopened_for_the_next_call() {
        let server = LegacySseServer::start(LegacySseBehavior {
            close_stream_on: Some("tools/call"),
            ..Default::default()
        });
        let registry = crate::initialize_registry(&[legacy_sse_config("reopening", &server)], None);
        assert!(registry.wait_for_startup(&|| false));
        assert!(registry.errors().is_empty(), "{:?}", registry.errors());
        let echo = registry
            .resolve_tool("mcp__reopening__echo")
            .expect("the echo tool is registered");

        let error = registry
            .call_tool(&echo, json!({"text": "first"}))
            .expect_err("the stream ended under the first call");
        let second = registry
            .call_tool(&echo, json!({"text": "second"}))
            .expect("the next call runs on a new event stream");

        assert!(
            error.starts_with(MCP_SSE_EVENT_STREAM_CLOSED),
            "unexpected error: {error}"
        );
        assert_eq!(second.output, "second");
        let trail = server.trail();
        assert_eq!(
            trail
                .iter()
                .filter(|request| *request == "GET /sse")
                .count(),
            2
        );
        assert_eq!(
            trail.last().map(String::as_str),
            Some("POST /messages?sessionId=legacy-2 tools/call")
        );
    }

    #[test]
    fn remote_transports_ask_for_prompts() {
        let streamable = StreamableHttpServer::start(StreamableHttpBehavior::default());
        let legacy = LegacySseServer::start(LegacySseBehavior::default());
        // The legacy server is reached through the fallback from streamable HTTP.
        for (config, server) in [
            (
                streamable_http_config("streamable", &streamable),
                &streamable,
            ),
            (legacy_sse_config("legacy", &legacy), &legacy),
        ] {
            let transport = connect(&config).expect("connect a remote MCP server");
            transport.initialize().expect("initialize");

            let listed = transport.list_prompts(None).expect("prompts/list");
            let expanded = transport
                .get_prompt("review_pr", json!({"pr": "123"}))
                .expect("prompts/get");

            assert_eq!(listed["prompts"][0]["name"], "review_pr", "{}", config.name);
            assert_eq!(
                expanded["messages"][0]["content"]["text"], "review 123",
                "{}",
                config.name
            );
            assert_eq!(
                server.requests_for("prompts/list").len(),
                1,
                "{}",
                config.name
            );
            let asked = server.requests_for("prompts/get");
            assert_eq!(asked.len(), 1, "{}", config.name);
            assert_eq!(
                asked[0].body["params"],
                json!({"name": "review_pr", "arguments": {"pr": "123"}}),
                "{}",
                config.name
            );
        }
    }

    fn streamable_http_config(name: &str, server: &HttpFixture) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            transport: McpTransportKind::Http,
            url: Some(server.url()),
            startup_timeout_ms: Some(5_000),
            tool_timeout_ms: Some(5_000),
            ..Default::default()
        }
    }

    /// A server that ends the listed sessions right after they start, with a
    /// transport already initialized into the first one.
    fn expiring_http_session(
        ended_sessions: Vec<&'static str>,
    ) -> (HttpFixture, Box<dyn McpTransport>) {
        let server = StreamableHttpServer::start(StreamableHttpBehavior {
            sessions: vec!["s1", "s2"],
            ended_sessions,
            ..Default::default()
        });
        let transport =
            connect(&streamable_http_config("expiring", &server)).expect("connect HTTP MCP");
        transport.initialize().expect("initialize");
        (server, transport)
    }

    /// How long an HTTP fixture waits for a request to arrive, or an event
    /// stream for its next event. Only a failing test waits this long.
    const FIXTURE_WAIT: Duration = Duration::from_secs(5);

    /// An HTTP server on a local port. It records every request, so a test
    /// can check exactly what Orca sent, then answers it with the handler it
    /// was started with. Each connection is served on its own thread.
    struct HttpFixture {
        addr: std::net::SocketAddr,
        requests: Arc<StdMutex<Vec<HttpExchange>>>,
        stopped: Arc<AtomicBool>,
    }

    /// A streamable HTTP MCP server. Like a real one it turns away requests
    /// that lack the headers the spec requires.
    struct StreamableHttpServer;

    #[derive(Clone)]
    struct StreamableHttpBehavior {
        /// The version the server answers `initialize` with.
        protocol_version: &'static str,
        /// The session ID each successive `initialize` hands out. With none,
        /// the server does not use sessions.
        sessions: Vec<&'static str>,
        /// Sessions the server ends right after they are initialized: every
        /// later request that carries one gets 404.
        ended_sessions: Vec<&'static str>,
        renew_tools_on_call: bool,
        /// The status the server acknowledges notifications with.
        notification_status: u16,
        /// Answer requests with an SSE stream that carries a log notification
        /// before the response, instead of a JSON body.
        event_stream: bool,
        /// Ask the client a question during `tools/call`, and answer the call
        /// with the action the client replied with.
        elicit: bool,
        /// Answer each request with an event stream that first sends the
        /// client a request of the server's with this method, as
        /// `ask-<the id of the client's request>`, and carries the response
        /// only once the client has answered it.
        asks_first: Option<&'static str>,
        /// Turn away each answer the client sends to a request of the
        /// server's, with 500.
        refuses_replies: bool,
    }

    impl Default for StreamableHttpBehavior {
        fn default() -> Self {
            Self {
                protocol_version: "2025-06-18",
                sessions: Vec::new(),
                ended_sessions: Vec::new(),
                renew_tools_on_call: false,
                notification_status: 202,
                event_stream: false,
                elicit: false,
                asks_first: None,
                refuses_replies: false,
            }
        }
    }

    /// One HTTP request the fixture received.
    #[derive(Clone, Debug)]
    struct HttpExchange {
        method: String,
        /// The request target: the path and any query.
        path: String,
        /// Header names are lower-cased.
        headers: Vec<(String, String)>,
        /// The JSON body, or null when there is none.
        body: Value,
    }

    impl HttpExchange {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }

        fn header_values(&self, name: &str) -> Vec<&str> {
            self.headers
                .iter()
                .filter(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
                .collect()
        }

        fn rpc_method(&self) -> Option<&str> {
            self.body.get("method").and_then(Value::as_str)
        }
    }

    impl StreamableHttpServer {
        fn start(behavior: StreamableHttpBehavior) -> HttpFixture {
            let initializations = AtomicUsize::new(0);
            HttpFixture::serve(move |stream, request, log| {
                serve_streamable_http(stream, request, &behavior, log, &initializations);
            })
        }
    }

    impl HttpFixture {
        /// Starts serving. Each request is read and recorded, then handed to
        /// `handle` along with every request recorded so far.
        fn serve(
            handle: impl Fn(&mut TcpStream, &HttpExchange, &StdMutex<Vec<HttpExchange>>)
            + Send
            + Sync
            + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind HTTP fixture");
            listener
                .set_nonblocking(true)
                .expect("set HTTP fixture nonblocking");
            let addr = listener.local_addr().expect("HTTP fixture address");
            let requests = Arc::new(StdMutex::new(Vec::new()));
            let stopped = Arc::new(AtomicBool::new(false));
            let log = Arc::clone(&requests);
            let stop = Arc::clone(&stopped);
            let handle = Arc::new(handle);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let log = Arc::clone(&log);
                            let handle = Arc::clone(&handle);
                            std::thread::spawn(move || {
                                let _ = stream.set_nonblocking(false);
                                let Some(request) = read_http_exchange(&mut stream) else {
                                    return;
                                };
                                log.lock().expect("fixture log").push(request.clone());
                                handle(&mut stream, &request, &log);
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                requests,
                stopped,
            }
        }

        fn url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn requests(&self) -> Vec<HttpExchange> {
            self.requests.lock().expect("fixture log").clone()
        }

        fn requests_for(&self, method: &str) -> Vec<HttpExchange> {
            self.requests()
                .into_iter()
                .filter(|request| request.rpc_method() == Some(method))
                .collect()
        }

        /// Each request received, named by its JSON-RPC method and followed
        /// by the session ID it carried.
        fn session_trail(&self) -> Vec<String> {
            self.requests()
                .iter()
                .map(|request| {
                    let method = request.rpc_method().unwrap_or(&request.method);
                    match request.header("mcp-session-id") {
                        Some(session) => format!("{method} {session}"),
                        None => method.to_string(),
                    }
                })
                .collect()
        }

        /// Each request received: its HTTP method and target, then its
        /// JSON-RPC method, if it has one.
        fn trail(&self) -> Vec<String> {
            self.requests()
                .iter()
                .map(|request| match request.rpc_method() {
                    Some(method) => format!("{} {} {method}", request.method, request.path),
                    None => format!("{} {}", request.method, request.path),
                })
                .collect()
        }

        fn wait_for_request(
            &self,
            matches: impl Fn(&HttpExchange) -> bool,
        ) -> Option<HttpExchange> {
            wait_in_log(&self.requests, matches)
        }
    }

    /// Waits up to [`FIXTURE_WAIT`] for a recorded request that `matches`.
    fn wait_in_log(
        log: &StdMutex<Vec<HttpExchange>>,
        matches: impl Fn(&HttpExchange) -> bool,
    ) -> Option<HttpExchange> {
        let deadline = Instant::now() + FIXTURE_WAIT;
        loop {
            if let Some(request) = log
                .lock()
                .expect("fixture log")
                .iter()
                .find(|request| matches(request))
            {
                return Some(request.clone());
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    impl Drop for HttpFixture {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
        }
    }

    fn serve_streamable_http(
        stream: &mut TcpStream,
        request: &HttpExchange,
        behavior: &StreamableHttpBehavior,
        log: &StdMutex<Vec<HttpExchange>>,
        initializations: &AtomicUsize,
    ) {
        if request.method == "DELETE" {
            return write_http_status(stream, 200);
        }
        let accept = request.header("accept").unwrap_or_default();
        if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
            return write_http_status(stream, 406);
        }
        if request
            .header("mcp-protocol-version")
            .is_some_and(|version| !["2025-06-18", "2025-03-26", "2024-11-05"].contains(&version))
        {
            return write_http_status(stream, 400);
        }
        let session = request.header("mcp-session-id");
        let id = request.body.get("id").cloned();
        if request.rpc_method() == Some("initialize") {
            // A new session starts from an initialize request without an ID.
            if session.is_some() {
                return write_http_status(stream, 400);
            }
            let assigned = behavior
                .sessions
                .get(initializations.fetch_add(1, Ordering::SeqCst))
                .copied();
            let result = json!({
                "protocolVersion": behavior.protocol_version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fixture", "version": "1"}
            });
            return write_rpc_result(stream, behavior, id, result, assigned, log);
        }
        let is_request = id.is_some() && request.rpc_method().is_some();
        if !behavior.sessions.is_empty() {
            let Some(session) = session else {
                return write_http_status(stream, 400);
            };
            if behavior.renew_tools_on_call
                && session == "s1"
                && request.rpc_method() == Some("tools/call")
            {
                return write_http_status(stream, 404);
            }
            if !behavior.sessions.contains(&session)
                || (is_request && behavior.ended_sessions.contains(&session))
            {
                return write_http_status(stream, 404);
            }
        }
        if !is_request {
            let status = match request.rpc_method() {
                Some(_) => behavior.notification_status,
                // The client's reply to a request from the server.
                None if behavior.refuses_replies => 500,
                None => 202,
            };
            return write_http_status(stream, status);
        }
        let result = match request.rpc_method() {
            Some("tools/list") => json!({"tools": [{
                "name": if behavior.renew_tools_on_call && session == Some("s2") { "search" } else { "echo" },
                "description": "echoes its text",
                "inputSchema": {"type": "object"}
            }]}),
            Some("tools/call")
                if behavior.renew_tools_on_call
                    && session == Some("s2")
                    && request.body["params"]["name"] != "search" =>
            {
                return write_http_status(stream, 400);
            }
            Some("tools/call") if behavior.elicit => {
                return elicit_before_answering(stream, id, log);
            }
            Some("tools/call") => json!({
                "content": [{
                    "type": "text",
                    "text": request.body["params"]["arguments"]["text"].clone()
                }],
                "isError": false
            }),
            Some("resources/list") => json!({"resources": []}),
            Some("prompts/list") => fixture_prompt_list(),
            Some("prompts/get") => fixture_prompt(&request.body),
            _ => json!({}),
        };
        write_rpc_result(stream, behavior, id, result, None, log);
    }

    fn write_rpc_result(
        stream: &mut TcpStream,
        behavior: &StreamableHttpBehavior,
        id: Option<Value>,
        result: Value,
        session: Option<&str>,
        log: &StdMutex<Vec<HttpExchange>>,
    ) {
        let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let session = session
            .map(|session| format!("mcp-session-id: {session}\r\n"))
            .unwrap_or_default();
        if let Some(method) = behavior.asks_first {
            let asked = format!("ask-{}", id.unwrap_or_default());
            let request = server_request(&asked, method);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n{session}connection: close\r\n\r\nevent: message\ndata: {request}\n\n"
            );
            let _ = stream.flush();
            if wait_in_log(log, |request| request.body["id"] == asked).is_some() {
                let _ = write!(stream, "event: message\ndata: {response}\n\n");
            }
            return;
        }
        let _ = if behavior.event_stream {
            let log = json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {"level": "info", "data": "working"}
            });
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n{session}connection: close\r\n\r\nevent: message\ndata: {log}\n\nevent: message\ndata: {response}\n\n"
            )
        } else {
            let body = response.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{session}connection: close\r\n\r\n{body}",
                body.len()
            )
        };
    }

    /// Streams an `elicitation/create` request, waits for the client's reply
    /// to reach the server, then answers the call with the replied action.
    fn elicit_before_answering(
        stream: &mut TcpStream,
        id: Option<Value>,
        log: &StdMutex<Vec<HttpExchange>>,
    ) {
        let question = json!({
            "jsonrpc": "2.0",
            "id": "prompt-1",
            "method": "elicitation/create",
            "params": {"message": "Proceed?", "requestedSchema": {"type": "object"}}
        });
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: message\ndata: {question}\n\n"
        );
        let _ = stream.flush();
        let Some(reply) = wait_in_log(log, |request| request.body["id"] == "prompt-1") else {
            return;
        };
        let answer = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{"type": "text", "text": reply.body["result"]["action"]}],
                "isError": false
            }
        });
        let _ = write!(stream, "event: message\ndata: {answer}\n\n");
    }

    fn write_http_status(stream: &mut TcpStream, status: u16) {
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            400 => "Bad Request",
            404 => "Not Found",
            405 => "Method Not Allowed",
            406 => "Not Acceptable",
            500 => "Internal Server Error",
            _ => "Unexpected",
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
    }

    /// Reads one request without panicking: a fixture thread outlives the
    /// assertions that would report it.
    fn read_http_exchange(stream: &mut TcpStream) -> Option<HttpExchange> {
        stream.set_read_timeout(Some(FIXTURE_WAIT)).ok()?;
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
            let mut lines = head.split("\r\n");
            let mut request_line = lines.next()?.split_whitespace();
            let method = request_line.next()?.to_string();
            let path = request_line.next()?.to_string();
            let headers = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
                .collect::<Vec<_>>();
            let length = headers
                .iter()
                .find(|(name, _)| name == "content-length")
                .and_then(|(_, value)| value.parse::<usize>().ok())
                .unwrap_or(0);
            let body_start = header_end + 4;
            if buffer.len() < body_start + length {
                continue;
            }
            let body = serde_json::from_slice(&buffer[body_start..body_start + length])
                .unwrap_or_default();
            return Some(HttpExchange {
                method,
                path,
                headers,
                body,
            });
        }
    }

    /// The auth of a server with no credentials: none is sent.
    fn no_auth(config: &McpServerConfig) -> Arc<RemoteAuth> {
        Arc::new(RemoteAuth::resolve(config, None).expect("resolve the auth"))
    }

    /// Connects over legacy SSE alone, with no credentials.
    fn legacy_sse(config: &McpServerConfig) -> Result<LegacySseTransport, String> {
        LegacySseTransport::connect(config, no_auth(config))
    }

    fn legacy_sse_config(name: &str, server: &HttpFixture) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            transport: McpTransportKind::Sse,
            url: Some(format!("{}/sse", server.url())),
            startup_timeout_ms: Some(5_000),
            tool_timeout_ms: Some(5_000),
            ..Default::default()
        }
    }

    /// A legacy HTTP+SSE MCP server (protocol 2024-11-05). A GET to `/sse`
    /// opens an event stream whose first event names the endpoint to POST
    /// messages to. Each POST gets a bare 202, and a request's response goes
    /// out as a `message` event on the stream, the only place a client can
    /// read it. A POST to `/sse` itself gets `post_status`, as from a server
    /// that predates streamable HTTP.
    struct LegacySseServer;

    #[derive(Clone)]
    struct LegacySseBehavior {
        /// The `endpoint` event's data. `{port}` stands for the server's
        /// port, and `{session}` for the ID of the session the stream opens.
        endpoint: &'static str,
        /// The status a POST to the stream's own url gets.
        post_status: u16,
        /// End the event stream, without an answer, the first time a request
        /// with this method arrives.
        close_stream_on: Option<&'static str>,
        /// Acknowledge requests with this method, but never answer them.
        unanswered: Option<&'static str>,
        /// Ask the client a question during `tools/call`, and answer the call
        /// with the action the client replied, or the error it replied with.
        elicit: bool,
        /// Ask the client a question as soon as the stream opens.
        elicit_unprompted: bool,
        /// During `tools/call`, send the client a request of the server's
        /// with this method, as `ask-1`, and answer the call only once the
        /// client has answered it.
        asks_first: Option<&'static str>,
        /// Send each answer in the same write as an event that has a line
        /// that is not UTF-8, just before it.
        unreadable_before_answers: bool,
    }

    impl Default for LegacySseBehavior {
        fn default() -> Self {
            Self {
                endpoint: "/messages?sessionId={session}",
                post_status: 405,
                close_stream_on: None,
                unanswered: None,
                elicit: false,
                elicit_unprompted: false,
                asks_first: None,
                unreadable_before_answers: false,
            }
        }
    }

    /// What the legacy fixture's connections share.
    #[derive(Default)]
    struct LegacySseState {
        /// Each open event stream, by session ID. It takes the events to
        /// write, or `None` to end the stream.
        streams: StdMutex<HashMap<String, mpsc::Sender<Option<String>>>>,
        /// How many streams have been opened.
        opened: AtomicUsize,
        /// How many questions have been asked during `tools/call`.
        questions: AtomicUsize,
        /// Whether a stream has been ended for `close_stream_on`.
        closed_one: AtomicBool,
    }

    impl LegacySseServer {
        fn start(behavior: LegacySseBehavior) -> HttpFixture {
            let state = LegacySseState::default();
            HttpFixture::serve(move |stream, request, log| {
                serve_legacy_sse(stream, request, &behavior, &state, log);
            })
        }
    }

    fn serve_legacy_sse(
        stream: &mut TcpStream,
        request: &HttpExchange,
        behavior: &LegacySseBehavior,
        state: &LegacySseState,
        log: &StdMutex<Vec<HttpExchange>>,
    ) {
        let (path, query) = request
            .path
            .split_once('?')
            .unwrap_or((request.path.as_str(), ""));
        match (request.method.as_str(), path) {
            ("GET", "/sse") => stream_legacy_events(stream, request, behavior, state),
            ("POST", "/sse") => write_http_status(stream, behavior.post_status),
            ("POST", "/messages") => {
                let events = query.strip_prefix("sessionId=").and_then(|session| {
                    state
                        .streams
                        .lock()
                        .expect("fixture streams")
                        .get(session)
                        .cloned()
                });
                match events {
                    Some(events) => {
                        answer_legacy_message(stream, request, behavior, state, log, &events)
                    }
                    // The session's stream has ended, or never existed.
                    None => write_http_status(stream, 404),
                }
            }
            _ => write_http_status(stream, 404),
        }
    }

    /// Holds a GET open as an event stream: the endpoint first, then each
    /// event the POST handlers send, until one of them ends the stream.
    fn stream_legacy_events(
        stream: &mut TcpStream,
        request: &HttpExchange,
        behavior: &LegacySseBehavior,
        state: &LegacySseState,
    ) {
        if !request
            .header("accept")
            .is_some_and(|accept| accept.contains("text/event-stream"))
        {
            return write_http_status(stream, 406);
        }
        let session = format!("legacy-{}", state.opened.fetch_add(1, Ordering::SeqCst) + 1);
        let port = stream.local_addr().expect("legacy fixture address").port();
        let endpoint = behavior
            .endpoint
            .replace("{port}", &port.to_string())
            .replace("{session}", &session);
        let (sender, events) = mpsc::channel();
        state
            .streams
            .lock()
            .expect("fixture streams")
            .insert(session.clone(), sender);
        let mut opening = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n\r\nevent: endpoint\ndata: {endpoint}\n\n"
        );
        if behavior.elicit_unprompted {
            opening.push_str(&legacy_event(&json!({
                "jsonrpc": "2.0",
                "id": "unprompted-1",
                "method": "elicitation/create",
                "params": {"message": "Anyone there?"}
            })));
        }
        let mut next = Some(opening);
        while let Some(event) = next {
            if stream
                .write_all(&wire_bytes(&event))
                .and_then(|()| stream.flush())
                .is_err()
            {
                break;
            }
            next = events.recv_timeout(FIXTURE_WAIT).ok().flatten();
        }
        state
            .streams
            .lock()
            .expect("fixture streams")
            .remove(&session);
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }

    /// Acknowledges a POSTed message with a bare 202, and answers a request
    /// on the event stream. The answer may reach the client before the 202.
    fn answer_legacy_message(
        stream: &mut TcpStream,
        request: &HttpExchange,
        behavior: &LegacySseBehavior,
        state: &LegacySseState,
        log: &StdMutex<Vec<HttpExchange>>,
        events: &mpsc::Sender<Option<String>>,
    ) {
        let (Some(id), Some(method)) = (request.body.get("id").cloned(), request.rpc_method())
        else {
            // A notification, or the client's reply to a question.
            return write_http_status(stream, 202);
        };
        if behavior.close_stream_on == Some(method)
            && !state.closed_one.swap(true, Ordering::SeqCst)
        {
            let _ = events.send(None);
            return write_http_status(stream, 202);
        }
        if behavior.unanswered == Some(method) {
            return write_http_status(stream, 202);
        }
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "legacy", "version": "1"}
            }),
            "tools/list" => json!({"tools": [{
                "name": "echo",
                "description": "echoes its text",
                "inputSchema": {"type": "object"}
            }]}),
            "tools/call" if behavior.elicit => {
                return ask_before_answering(stream, id, state, log, events);
            }
            "tools/call" if behavior.asks_first.is_some() => {
                return ask_first_then_answer(stream, request, id, behavior, log, events);
            }
            "tools/call" => json!({
                "content": [{
                    "type": "text",
                    "text": request.body["params"]["arguments"]["text"].clone()
                }],
                "isError": false
            }),
            "prompts/list" => fixture_prompt_list(),
            "prompts/get" => fixture_prompt(&request.body),
            _ => json!({}),
        };
        let answer = legacy_event(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
        let _ = events.send(Some(if behavior.unreadable_before_answers {
            format!("event: message\ndata: {NOT_UTF8}\n\n{answer}")
        } else {
            answer
        }));
        write_http_status(stream, 202);
    }

    /// Asks the client a question on the event stream, waits for its reply,
    /// then answers the call with the action the client replied, or with the
    /// message of the error it replied with.
    fn ask_before_answering(
        stream: &mut TcpStream,
        id: Value,
        state: &LegacySseState,
        log: &StdMutex<Vec<HttpExchange>>,
        events: &mpsc::Sender<Option<String>>,
    ) {
        let question = format!(
            "prompt-{}",
            state.questions.fetch_add(1, Ordering::SeqCst) + 1
        );
        let _ = events.send(Some(legacy_event(&json!({
            "jsonrpc": "2.0",
            "id": question,
            "method": "elicitation/create",
            "params": {"message": "Proceed?", "requestedSchema": {"type": "object"}}
        }))));
        write_http_status(stream, 202);
        let Some(reply) = wait_in_log(log, |request| request.body["id"] == question) else {
            return;
        };
        let text = reply.body["result"]["action"]
            .as_str()
            .or_else(|| reply.body["error"]["message"].as_str())
            .unwrap_or_default();
        let _ = events.send(Some(legacy_event(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"content": [{"type": "text", "text": text}], "isError": false}
        }))));
    }

    /// Sends the client the request `behavior.asks_first` names on the event
    /// stream, waits for its answer, and then answers the call with its
    /// text.
    fn ask_first_then_answer(
        stream: &mut TcpStream,
        request: &HttpExchange,
        id: Value,
        behavior: &LegacySseBehavior,
        log: &StdMutex<Vec<HttpExchange>>,
        events: &mpsc::Sender<Option<String>>,
    ) {
        let method = behavior.asks_first.unwrap_or("ping");
        let _ = events.send(Some(legacy_event(&server_request("ask-1", method))));
        write_http_status(stream, 202);
        if wait_in_log(log, |request| request.body["id"] == "ask-1").is_none() {
            return;
        }
        let text = request.body["params"]["arguments"]["text"].clone();
        let _ = events.send(Some(legacy_event(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"content": [{"type": "text", "text": text}], "isError": false}
        }))));
    }

    /// A request of the server's with `method`, as `id`. A question
    /// (`elicitation/create`) asks "Proceed?".
    fn server_request(id: &str, method: &str) -> Value {
        let mut request = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if method == "elicitation/create" {
            request["params"] =
                json!({"message": "Proceed?", "requestedSchema": {"type": "object"}});
        }
        request
    }

    fn legacy_event(message: &Value) -> String {
        format!("event: message\ndata: {message}\n\n")
    }

    /// Stands, in an event the fixture sends, for a byte that is not UTF-8.
    const NOT_UTF8: &str = "<not-utf-8>";

    /// What goes on the wire for `event`: its bytes, with a `0xff` where
    /// [`NOT_UTF8`] stands.
    fn wire_bytes(event: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (index, part) in event.split(NOT_UTF8).enumerate() {
            if index > 0 {
                bytes.push(0xff);
            }
            bytes.extend_from_slice(part.as_bytes());
        }
        bytes
    }

    /// The prompts the HTTP fixtures offer.
    fn fixture_prompt_list() -> Value {
        json!({"prompts": [{
            "name": "review_pr",
            "arguments": [{"name": "pr", "required": true}]
        }]})
    }

    /// The HTTP fixtures' answer to the `prompts/get` request `body`: one
    /// message naming the `pr` argument.
    fn fixture_prompt(body: &Value) -> Value {
        let pr = body["params"]["arguments"]["pr"]
            .as_str()
            .unwrap_or_default();
        json!({"messages": [{
            "role": "user",
            "content": {"type": "text", "text": format!("review {pr}")}
        }]})
    }
}
