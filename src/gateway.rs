//! # The MCP server exposed to (downstream) clients
//!
//! [`Gateway`] implements rmcp's `ServerHandler` trait: rmcp handles the protocol (JSON-RPC,
//! HTTP transport, version negotiation) and calls our methods for each request. The trait is
//! implemented **by hand** (without the `#[tool]` macros) because the list of exposed tools
//! is dynamic: it depends on the upstreams.
//!
//! ## Exposed tools
//!
//! | `tool_search.enabled` | `tools/list` returns |
//! | --- | --- |
//! | `true` (default) | `search_tools`, `call_tool`, `send_feedback` |
//! | `false` | `send_feedback` + every upstream tool, under its name `{server}_{tool}` |
//!
//! In both modes, a direct call to `{server}_{tool}` is accepted.
//!
//! ## Typing of `call_tool`
//!
//! The target tool's arguments are only known at runtime (its `inputSchema`): they cannot be
//! typed statically. So we mirror the protocol shape **exactly** (`CallToolRequestParams`:
//! `name` + `arguments` JSON object) — see [`CallToolArgs`] — and validate `arguments`
//! against the target tool's schema before calling it.
//!
//! ## Two levels of error (as recommended by the MCP spec)
//!
//! - **Tool error** (`CallToolResult { isError: true }`): anything the LLM can fix or work
//!   around — unknown tool, invalid arguments, unreachable upstream, timeout, saturation.
//!   The message is written for it.
//! - **JSON-RPC error** (`Err(McpError)`): malformed requests (parameters of our own tools
//!   that cannot be deserialized). Clients often display them opaquely.
//!
//! ## Lifecycle of a `call_tool` request
//!
//! ```text
//! 1. read the current catalog (ArcSwap::load, lock-free)
//! 2. resolve the exposed name → (server, upstream name)   otherwise: error + close names
//! 3. validate the arguments (compiled JSON Schema)        otherwise: detailed error
//! 4. acquire a permit on the server                       otherwise: "saturated"
//! 5. call the upstream (timeout, progress, cancellation)
//! 6. return the upstream result AS IS (content, structuredContent, isError, _meta…)
//! ```
//!
//! These steps live in `Gateway::invoke`, which knows nothing about the shape of the reply:
//! a failure is an `InvokeError`, whose `Display` is the message written for the LLM.
//! `Gateway::forward` adapts it to a client request and turns the error into a tool error.

use std::{sync::Arc, time::Instant};

use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::common::schema_for_type,
    model::{
        CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock,
        Implementation, JsonObject, ListResourceTemplatesResult, ListResourcesResult,
        ListToolsResult, PaginatedRequestParams, ProgressToken, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, ServerCapabilities, ServerConfig, Tool,
    },
    service::{Peer, RequestContext},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    catalog, limits::Rejected, state::AppState, telemetry::metric, upstream::UpstreamError,
};

/// Names of the gateway's own tools.
pub const SEARCH_TOOLS: &str = "search_tools";
pub const CALL_TOOL: &str = "call_tool";
pub const SEND_FEEDBACK: &str = "send_feedback";

/// Size caps (in characters) of the free text the gateway accepts. The endpoint is public and
/// unauthenticated: without them, a single request (up to rmcp's 4 MiB body limit) could
/// write megabytes into the logs or run a search over a huge query.
pub const MAX_QUERY_CHARS: usize = 500;
pub const MAX_AUTHOR_CHARS: usize = 200;
pub const MAX_FEEDBACK_CHARS: usize = 4000;
/// Unknown names chosen by the client are cut to this length before being echoed in an
/// error, logged or searched.
const MAX_ECHOED_NAME_CHARS: usize = 128;

// ---------------------------------------------------------------------------------------------
// Arguments of the gateway's tools
// ---------------------------------------------------------------------------------------------
// The `///` comments on fields become the descriptions of the JSON Schema exposed to the
// client (through `schemars`): they are therefore written for the LLM.

/// Arguments of `search_tools`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchToolsArgs {
    /// Keywords describing what you want to do, preferably in the language of the tool
    /// descriptions (e.g. "geocode an address", "population datasets"). At most 500
    /// characters.
    pub query: String,
    /// Maximum number of results (capped by the gateway configuration).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Arguments of `call_tool`: same shape as the MCP protocol's `CallToolRequestParams`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallToolArgs {
    /// Full name of the tool to call, as returned by search_tools: "{server}_{tool}".
    pub name: String,
    /// The tool's arguments: a JSON object matching its inputSchema (not a string).
    #[serde(default)]
    pub arguments: JsonObject,
}

/// Arguments of `send_feedback`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SendFeedbackArgs {
    /// Name of the server concerned (a registry server, see catalog://servers).
    pub server: String,
    /// Author of the feedback (name, identifier or role). At most 200 characters.
    pub author: String,
    /// The feedback: problem encountered, unexpected behavior, suggestion… At most 4000
    /// characters.
    pub feedback: String,
}

// ---------------------------------------------------------------------------------------------
// Relayed calls: context and errors
// ---------------------------------------------------------------------------------------------

/// Where a relayed call comes from (`via` field of the "tool call" log).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Via {
    /// A client request: `call_tool`, or the tool's exposed name.
    Direct,
    /// A script run by the code mode.
    #[expect(dead_code, reason = "constructed once execute_code exists")]
    Code,
}

impl Via {
    fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Code => "code",
        }
    }
}

/// What [`Gateway::invoke`] needs to know about its caller.
pub(crate) struct InvokeCx<'a> {
    /// Cancelling this token drops the upstream call.
    pub cancel: &'a CancellationToken,
    /// Downstream client and token to relay the upstream's progress to, if it asked for it.
    pub progress: Option<(Peer<RoleServer>, ProgressToken)>,
    /// The client's request, whose MRTR fields are forwarded. `None` from a script.
    pub original: Option<&'a CallToolRequestParams>,
    /// Origin of the call, for the logs.
    pub via: Via,
}

/// Why a relayed call produced no upstream result.
///
/// `Display` is the full message shown to the LLM: it must stay actionable.
#[derive(Debug, thiserror::Error)]
pub(crate) enum InvokeError {
    /// The name is not in the catalog.
    #[error("unknown tool '{name}'. {}", unknown_tool_hint(.suggestions))]
    UnknownTool {
        /// Requested name, already truncated.
        name: String,
        /// Close names, best first.
        suggestions: Vec<String>,
    },
    /// The arguments do not match the tool's `inputSchema`.
    #[error(
        "invalid arguments for '{name}':\n{}\nCheck its inputSchema (search_tools).",
        .errors.join("\n")
    )]
    InvalidArguments {
        name: String,
        /// Lines produced by [`validation_errors`].
        errors: Vec<String>,
    },
    /// No free permit on the server.
    #[error(transparent)]
    Rejected(#[from] Rejected),
    /// The caller cancelled during the upstream call.
    #[error("call cancelled by the client")]
    Cancelled,
    /// The upstream is unreachable, too slow or answered with a protocol error.
    #[error("{0}. Check catalog://servers for the servers' status.")]
    Upstream(#[from] UpstreamError),
}

fn unknown_tool_hint(suggestions: &[String]) -> String {
    if suggestions.is_empty() {
        "Use search_tools to find the right name.".to_owned()
    } else {
        format!(
            "Close names: {}. Use search_tools if in doubt.",
            suggestions.join(", ")
        )
    }
}

/// Validates `value` and yields one `- {path}: {message}` line per error (none if valid).
/// Lazy, so that a caller can keep only the first ones.
fn validation_errors<'a>(
    validator: &'a jsonschema::Validator,
    value: &'a Value,
) -> impl Iterator<Item = String> + 'a {
    validator.iter_errors(value).map(|e| {
        let path = e.instance_path().to_string();
        let path = if path.is_empty() {
            "(root)".to_owned()
        } else {
            path
        };
        format!("- {path}: {e}")
    })
}

// ---------------------------------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------------------------------

/// The gateway's MCP handler. Cheaply cloned (an `Arc`) for each HTTP request.
#[derive(Clone)]
pub struct Gateway {
    state: Arc<AppState>,
}

impl Gateway {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }

    fn search_enabled(&self) -> bool {
        self.state.config.gateway.tool_search.enabled
    }

    /// Definitions of the gateway's own tools.
    fn gateway_tools(&self) -> Vec<Tool> {
        let mut tools = Vec::new();
        if self.search_enabled() {
            tools.push(Tool::new(
                SEARCH_TOOLS,
                "Searches for tools across all the gateway's servers (full-text search). \
                 Returns, for each tool, the name to call, its inputSchema and, when declared, \
                 its outputSchema (shape of the structuredContent returned). \
                 Use it before call_tool.",
                schema_for_type::<SearchToolsArgs>(),
            ));
            tools.push(Tool::new(
                CALL_TOOL,
                "Calls a tool of one of the gateway's servers. `name` is the full name returned by \
                 search_tools ({server}_{tool}); `arguments` is a JSON object matching its inputSchema.",
                schema_for_type::<CallToolArgs>(),
            ));
        }
        tools.push(Tool::new(
            SEND_FEEDBACK,
            "Reports a problem or a remark about one of the gateway's servers. \
             The feedback is recorded in the gateway log.",
            schema_for_type::<SendFeedbackArgs>(),
        ));
        tools
    }

    /// Instructions sent to the client on connection: the mechanics in brief + the list of
    /// servers (generated from the registry, never written by hand).
    fn instructions(&self) -> String {
        let cfg = &self.state.config;
        let mut text = format!(
            "{}: MCP gateway that aggregates several servers.\n",
            cfg.gateway.name
        );
        if self.search_enabled() {
            text.push_str(
                "The servers' tools are not listed directly: search for them with \
                 search_tools, then call them with call_tool (full name {server}_{tool}).\n",
            );
        } else {
            text.push_str("The servers' tools are exposed under the name {server}_{tool}.\n");
        }
        text.push_str("\nAvailable servers:\n");
        for s in cfg.enabled_servers() {
            let domain = s
                .domain
                .as_deref()
                .map(|d| format!(" [{d}]"))
                .unwrap_or_default();
            let description = s.description.as_deref().unwrap_or("");
            text.push_str(&format!("- {}{domain}: {description}\n", s.name));
        }
        let catalog = &cfg.gateway.catalog;
        if catalog.enabled {
            text.push_str("\nCatalog as resources: catalog://servers, catalog://domains");
            if catalog.include_tool_inventory {
                text.push_str(", catalog://servers/{name}/tools");
            }
            text.push('.');
            if catalog.include_guide {
                text.push_str(" Read catalog://guide for detailed usage instructions.");
            }
            text.push('\n');
        }
        text
    }

    // --- search_tools ---------------------------------------------------------------------

    fn search_tools(&self, args: SearchToolsArgs) -> CallToolResult {
        if let Some(error) = too_long("query", &args.query, MAX_QUERY_CHARS) {
            return error;
        }
        metrics::counter!(metric::SEARCH_QUERIES).increment(1);
        let max = self.state.config.gateway.tool_search.max_results;
        let limit = args.limit.unwrap_or(max).clamp(1, max);

        let catalog = self.state.catalog.load();
        let results: Vec<Value> = catalog
            .index
            .search(&args.query, limit)
            .into_iter()
            .filter_map(|hit| catalog.tools.get(&hit.name).map(|entry| (hit, entry)))
            .map(|(hit, entry)| {
                // Return the full inputSchema: without it, the LLM cannot build call_tool's
                // `arguments` correctly. The outputSchema, when declared, tells it the shape
                // of the structuredContent it will receive.
                let mut value = json!({
                    "name": hit.name,
                    "server": entry.server,
                    "title": entry.tool.title,
                    "description": entry.tool.description,
                    "input_schema": entry.tool.input_schema,
                    "annotations": entry.tool.annotations,
                    "score": hit.score,
                });
                catalog::insert_output_schema(&mut value, &entry.tool);
                value
            })
            .collect();

        let mut value = json!({ "query": args.query, "results": results });
        if results.is_empty() {
            value["hint"] =
                json!("No tool found: rephrase with other keywords or check catalog://servers.");
        }
        // `structured` fills structuredContent AND a text block with the same JSON (for
        // clients that only read `content`).
        CallToolResult::structured(value)
    }

    // --- send_feedback --------------------------------------------------------------------

    fn send_feedback(&self, args: SendFeedbackArgs) -> CallToolResult {
        if !self.state.upstreams.contains_key(&args.server) {
            let known: Vec<&str> = self.state.upstreams.keys().map(String::as_str).collect();
            return tool_error(format!(
                "unknown server '{}'. Registry servers: {}",
                truncate(&args.server, MAX_ECHOED_NAME_CHARS),
                known.join(", ")
            ));
        }
        if let Some(error) = too_long("author", &args.author, MAX_AUTHOR_CHARS)
            .or_else(|| too_long("feedback", &args.feedback, MAX_FEEDBACK_CHARS))
        {
            return error;
        }
        // The FEEDBACK label makes it possible to filter these lines in Loki/Grafana.
        tracing::info!(
            label = "FEEDBACK",
            server = %args.server,
            author = %args.author,
            feedback = %args.feedback,
            "FEEDBACK"
        );
        metrics::counter!(metric::FEEDBACKS, "server" => args.server.clone()).increment(1);
        CallToolResult::success(vec![ContentBlock::text(
            "Thank you, your feedback has been recorded.",
        )])
    }

    // --- call_tool (relay to an upstream) ------------------------------------------------

    /// Relays a client request to the upstream tool `name`: thin adapter over
    /// [`Gateway::invoke`] that turns its errors into tool errors.
    async fn forward(
        &self,
        name: &str,
        arguments: JsonObject,
        original: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResponse {
        let cx = InvokeCx {
            cancel: &context.ct,
            progress: context
                .meta
                .get_progress_token()
                .map(|token| (context.peer.clone(), token)),
            original: Some(original),
            via: Via::Direct,
        };
        match self.invoke(name, arguments, cx).await {
            Ok(response) => response,
            Err(e) => tool_error(e.to_string()).into(),
        }
    }

    /// Calls the upstream tool `name` and returns its response untouched. See "Lifecycle of a
    /// `call_tool` request" above. Every outcome is logged and counted here.
    pub(crate) async fn invoke(
        &self,
        name: &str,
        arguments: JsonObject,
        cx: InvokeCx<'_>,
    ) -> Result<CallToolResponse, InvokeError> {
        let started = Instant::now();
        let via = cx.via;

        // 1-2. Resolve the name in the current catalog.
        let catalog = self.state.catalog.load();
        let Some(entry) = catalog.tools.get(name) else {
            // `name` comes from the client (often a name made up by the LLM): cut it before
            // searching, logging or echoing it.
            let name = truncate(name, MAX_ECHOED_NAME_CHARS);
            let suggestions: Vec<String> = catalog
                .index
                .search(name, 3)
                .into_iter()
                .map(|h| h.name)
                .collect();
            // Metric label "unknown", never the requested name: it is chosen by the client of a
            // public endpoint, so it would let anyone create Prometheus series at will. The
            // real name only goes to the log.
            tracing::info!(requested_tool = name, "unknown tool requested");
            record_call("unknown", UNKNOWN_TOOL, "invalid", via, started, None);
            return Err(InvokeError::UnknownTool {
                name: name.to_owned(),
                suggestions,
            });
        };
        let server = entry.server.as_str();

        // 3. Validate the arguments against the target tool's inputSchema.
        let arguments = Value::Object(arguments);
        if let Some(validator) = &entry.validator {
            let errors: Vec<String> = validation_errors(validator, &arguments).collect();
            if !errors.is_empty() {
                record_call(server, name, "invalid", via, started, None);
                return Err(InvokeError::InvalidArguments {
                    name: name.to_owned(),
                    errors,
                });
            }
        }
        let Value::Object(arguments) = arguments else {
            unreachable!()
        };

        // 4. Concurrency permits (released automatically at the end of the function).
        let upstream = &self.state.upstreams[server];
        let _permit = match self.state.limits.acquire(upstream).await {
            Ok(permit) => permit,
            Err(rejected) => {
                record_call(server, name, "rejected", via, started, None);
                return Err(rejected.into());
            }
        };

        // 5. Upstream call. The MRTR fields (inputResponses / requestState) are forwarded so
        //    that a multi-round upstream ↔ downstream client exchange works through the gateway.
        let mut params = CallToolRequestParams::new(entry.upstream_name.clone());
        params.arguments = Some(arguments);
        if let Some(original) = cx.original {
            params.input_responses = original.input_responses.clone();
            params.request_state = original.request_state.clone();
        }

        let upstream_started = Instant::now();
        let outcome = tokio::select! {
            r = upstream.call_tool(params, cx.progress) => Some(r),
            // The caller cancelled: drop the upstream call (rmcp notifies the upstream).
            _ = cx.cancel.cancelled() => None,
        };
        let upstream_elapsed = upstream_started.elapsed();

        // 6. Upstream result returned as is.
        match outcome {
            None => {
                record_call(
                    server,
                    name,
                    "cancelled",
                    via,
                    started,
                    Some(upstream_elapsed),
                );
                Err(InvokeError::Cancelled)
            }
            Some(Ok(response)) => {
                let status = match &response {
                    CallToolResponse::Complete(r) if r.is_error == Some(true) => "tool_error",
                    _ => "ok",
                };
                record_call(server, name, status, via, started, Some(upstream_elapsed));
                Ok(response)
            }
            Some(Err(e)) => {
                let status = match e {
                    UpstreamError::Timeout { .. } => "timeout",
                    _ => "upstream_error",
                };
                record_call(server, name, status, via, started, Some(upstream_elapsed));
                Err(e.into())
            }
        }
    }
}

/// Value of the `tool` label (metrics and logs) for a call to a name that is not in the catalog.
const UNKNOWN_TOOL: &str = "unknown";

/// The first `max` characters of `text` (on a character boundary).
fn truncate(text: &str, max: usize) -> &str {
    text.char_indices()
        .nth(max)
        .map_or(text, |(end, _)| &text[..end])
}

/// Tool error if `value` exceeds `max` characters, so the LLM can shorten it and retry.
fn too_long(field: &str, value: &str, max: usize) -> Option<CallToolResult> {
    let length = value.chars().count();
    (length > max).then(|| {
        tool_error(format!(
            "`{field}` is too long ({length} characters, at most {max}): shorten it and retry."
        ))
    })
}

/// Error result readable by the LLM (`isError: true`).
fn tool_error(message: String) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(message)])
}

/// Deserializes the arguments of a gateway tool. Failure = malformed request
/// → JSON-RPC `invalid_params` error.
fn parse_args<T: serde::de::DeserializeOwned>(
    tool: &str,
    arguments: Option<JsonObject>,
) -> Result<T, McpError> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|e| McpError::invalid_params(format!("invalid arguments for {tool}: {e}"), None))
}

/// Log + metrics of a relayed call. `via` only goes to the log.
fn record_call(
    server: &str,
    tool: &str,
    status: &'static str,
    via: Via,
    started: Instant,
    upstream_elapsed: Option<std::time::Duration>,
) {
    let total = started.elapsed();
    metrics::counter!(metric::TOOL_CALLS, "server" => server.to_owned(), "tool" => tool.to_owned(), "status" => status)
        .increment(1);
    metrics::histogram!(metric::TOOL_CALL_DURATION, "server" => server.to_owned())
        .record(total.as_secs_f64());
    if let Some(upstream) = upstream_elapsed {
        metrics::histogram!(metric::GATEWAY_OVERHEAD)
            .record(total.saturating_sub(upstream).as_secs_f64());
    }
    tracing::info!(
        server,
        tool,
        status,
        via = via.as_str(),
        duration_ms = total.as_millis() as u64,
        upstream_ms = upstream_elapsed.map(|d| d.as_millis() as u64),
        "tool call"
    );
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder().enable_tools();
        let capabilities = if self.state.config.gateway.catalog.enabled {
            capabilities.enable_resources().build()
        } else {
            capabilities.build()
        };
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(
                self.state.config.gateway.name.clone(),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(self.instructions())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = self.gateway_tools();
        let ttl_ms = if self.search_enabled() {
            // The gateway's three tools do not change during the pod's lifetime.
            3_600_000
        } else {
            let catalog = self.state.catalog.load();
            tools.extend(catalog.tools.values().map(|e| e.tool.clone()));
            // Upstream tools may change at the next refresh.
            let min_ttl = self
                .state
                .enabled_upstreams()
                .map(|u| u.config.cache_ttl)
                .min();
            min_ttl.unwrap_or(300) * 1000
        };
        // The list is the same for every client → shared cache allowed (`public`).
        Ok(ListToolsResult::with_all_items(tools)
            .with_ttl_ms(ttl_ms)
            .with_cache_scope(CacheScope::Public))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let search = self.search_enabled();
        match request.name.as_ref() {
            SEARCH_TOOLS if search => {
                let args: SearchToolsArgs = parse_args(SEARCH_TOOLS, request.arguments.clone())?;
                Ok(self.search_tools(args).into())
            }
            CALL_TOOL if search => {
                let args: CallToolArgs = parse_args(CALL_TOOL, request.arguments.clone())?;
                Ok(self
                    .forward(&args.name, args.arguments, &request, &context)
                    .await)
            }
            SEND_FEEDBACK => {
                let args: SendFeedbackArgs = parse_args(SEND_FEEDBACK, request.arguments.clone())?;
                Ok(self.send_feedback(args).into())
            }
            // Direct call of an upstream tool by its exposed name.
            name => {
                let arguments = request.arguments.clone().unwrap_or_default();
                Ok(self.forward(name, arguments, &request, &context).await)
            }
        }
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        // Resources depend on the registry (fixed for the pod's lifetime): one-hour cache.
        Ok(
            ListResourcesResult::with_all_items(catalog::list_resources(&self.state))
                .with_ttl_ms(3_600_000)
                .with_cache_scope(CacheScope::Public),
        )
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        Ok(
            ListResourceTemplatesResult::with_all_items(catalog::list_templates(&self.state))
                .with_ttl_ms(3_600_000)
                .with_cache_scope(CacheScope::Public),
        )
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let contents = catalog::read(&self.state, &request.uri).await?;
        // Server status changes: no cache (ttl 0).
        let mut result = ReadResourceResult::new(vec![contents]);
        result.ttl_ms = Some(0);
        result.cache_scope = Some(CacheScope::Public);
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_cuts_on_character_boundaries() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc");
        // Multi-byte characters: never cut in the middle of one.
        assert_eq!(truncate("éééé", 2), "éé");
    }

    #[test]
    fn too_long_counts_characters_not_bytes() {
        assert!(too_long("f", &"é".repeat(10), 10).is_none());
        let error = too_long("f", &"a".repeat(11), 10).expect("too long");
        assert_eq!(error.is_error, Some(true));
    }

    // The messages of `InvokeError` are read by the LLM: any change must be deliberate.

    #[test]
    fn unknown_tool_message_lists_close_names() {
        let error = InvokeError::UnknownTool {
            name: "mock_eco".to_owned(),
            suggestions: vec!["mock_echo".to_owned(), "mock_slow".to_owned()],
        };
        assert_eq!(
            error.to_string(),
            "unknown tool 'mock_eco'. Close names: mock_echo, mock_slow. \
             Use search_tools if in doubt."
        );
    }

    #[test]
    fn unknown_tool_message_without_close_names() {
        let error = InvokeError::UnknownTool {
            name: "zzz".to_owned(),
            suggestions: Vec::new(),
        };
        assert_eq!(
            error.to_string(),
            "unknown tool 'zzz'. Use search_tools to find the right name."
        );
    }

    #[test]
    fn invalid_arguments_message_lists_every_error() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "integer"},
                "b": {"type": "integer"},
                "c": {"type": "integer"},
            },
            "required": ["text"],
        });
        let validator = jsonschema::validator_for(&schema).unwrap();
        let arguments = json!({"a": "x", "b": "y", "c": "z"});
        let error = InvokeError::InvalidArguments {
            name: "mock_echo".to_owned(),
            errors: validation_errors(&validator, &arguments).collect(),
        };
        assert_eq!(
            error.to_string(),
            "invalid arguments for 'mock_echo':\n\
             - (root): \"text\" is a required property\n\
             - /a: \"x\" is not of type \"integer\"\n\
             - /b: \"y\" is not of type \"integer\"\n\
             - /c: \"z\" is not of type \"integer\"\n\
             Check its inputSchema (search_tools)."
        );
    }

    #[test]
    fn rejected_message() {
        let error = InvokeError::from(Rejected {
            server: "mock".to_owned(),
            limit: 2,
        });
        assert_eq!(
            error.to_string(),
            "server 'mock' is saturated (at most 2 concurrent calls): try again in a few seconds"
        );
    }

    #[test]
    fn cancelled_message() {
        assert_eq!(
            InvokeError::Cancelled.to_string(),
            "call cancelled by the client"
        );
    }

    #[test]
    fn upstream_message_points_to_the_servers_status() {
        let error = InvokeError::from(UpstreamError::Timeout {
            server: "mock".to_owned(),
            timeout: std::time::Duration::from_secs(2),
        });
        assert_eq!(
            error.to_string(),
            "upstream server 'mock' did not respond within 2s. \
             Check catalog://servers for the servers' status."
        );
    }
}
