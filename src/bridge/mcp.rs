use super::{
    service::{Client, Request, Service, Stop},
    types::{
        ApiError, ArtifactPage, ArtifactRef, Empty, JobPage, JobRef, LogPage, Page, Resume,
        SessionRef, Submit,
    },
};
use rmcp::{
    ErrorData, RoleServer, ServerHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
        JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
        ServerConfig, Tool, ToolAnnotations,
    },
    service::{RequestContext, RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{Transport, async_rw::AsyncRwTransport},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{borrow::Cow, io, sync::Arc, time::Duration};
use tokio::io::{Stdin, Stdout};
use tokio_util::sync::CancellationToken;

mod stdio_input;

const INPUT_LIMIT: usize = 512 * 1024;
const OUTPUT_LIMIT: usize = 256 * 1024;
const PROTOCOLS: &[ProtocolVersion] =
    &[ProtocolVersion::V_2025_11_25, ProtocolVersion::V_2026_07_28];
const TOOLS: &[(&str, &str)] = &[
    (
        "codex_get_server_info",
        "Get the bridge and MCP protocol versions.",
    ),
    ("codex_health", "Get bridge readiness and storage capacity."),
    (
        "codex_list_workspaces",
        "List the configured workspace IDs and their permissions.",
    ),
    (
        "codex_submit",
        "Submit a job and return its ID without waiting for execution.",
    ),
    ("codex_status", "Get the current state of a job."),
    (
        "codex_result",
        "Get a terminal job's result and permitted response text.",
    ),
    ("codex_cancel", "Cancel a queued or running job."),
    ("codex_log", "Get permitted job transition summaries."),
    ("codex_list", "List visible job history."),
    (
        "codex_artifacts",
        "List permitted artifact metadata from a terminal job.",
    ),
    (
        "codex_artifact_content",
        "Get a saved and currently permitted artifact snapshot.",
    ),
    (
        "codex_resume",
        "Submit a new job linked to an eligible completed session.",
    ),
    (
        "codex_invalidate_session",
        "Permanently revoke Bridge resume eligibility for one session on explicit human instruction.",
    ),
];

struct McpServer {
    name: String,
    resume_enabled: bool,
    invalidate_session_enabled: bool,
    client: Client,
    tools: Vec<Tool>,
}

impl McpServer {
    async fn dispatch(&self, call: CallToolRequestParams) -> Result<Value, ApiError> {
        let args = call.arguments.unwrap_or_default();
        let request = match call.name.as_ref() {
            "codex_get_server_info" => {
                arguments::<Empty>(args)?;
                return Ok(json!({
                    "name": self.name, "bridge_version": env!("CARGO_PKG_VERSION"),
                    "tool_schema_version": 4, "transport": "stdio",
                    "protocol_versions": PROTOCOLS, "resume_enabled": self.resume_enabled,
                    "invalidate_session_enabled": self.invalidate_session_enabled,
                }));
            }
            "codex_health" => {
                arguments::<Empty>(args)?;
                Request::Health
            }
            "codex_list_workspaces" => Request::Workspaces(arguments::<Page>(args)?),
            "codex_submit" => Request::Submit(arguments::<Submit>(args)?),
            "codex_status" => Request::Status(arguments::<JobRef>(args)?.job_id),
            "codex_result" => Request::Result(arguments::<JobRef>(args)?.job_id),
            "codex_cancel" => Request::Cancel(arguments::<JobRef>(args)?.job_id),
            "codex_log" => Request::Log(arguments::<LogPage>(args)?),
            "codex_artifacts" => Request::Artifacts(arguments::<ArtifactPage>(args)?),
            "codex_artifact_content" => Request::ArtifactContent(arguments::<ArtifactRef>(args)?),
            "codex_list" => Request::Jobs(arguments::<JobPage>(args)?),
            "codex_resume" => Request::Resume(arguments::<Resume>(args)?),
            "codex_invalidate_session" => {
                Request::InvalidateSession(arguments::<SessionRef>(args)?.session_id)
            }
            _ => return Err(ApiError::Internal),
        };
        self.client.request(request).await
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                self.name.clone(),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_instructions("List workspaces before submitting. Supply a request_id for each new submit. If its response is lost, resend the same request_id and arguments. Poll codex_status, then call codex_result at terminal state. codex_cancel requests a stop.")
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(PROTOCOLS)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        if request.is_some_and(|request| request.cursor.is_some()) {
            return Err(ErrorData::invalid_params(
                "Unknown tools list cursor.",
                None,
            ));
        }
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    async fn call_tool(
        &self,
        call: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if !self.tools.iter().any(|tool| tool.name == call.name) {
            return Err(ErrorData::invalid_params("Unknown tool.", None));
        }
        let result = tokio::select! {
            biased;
            _ = context.ct.cancelled() => return Err(ErrorData::invalid_request("Request cancelled.", None)),
            result = self.dispatch(call) => result,
        };
        Ok(match result {
            Ok(value) => bounded_result(value),
            Err(error) => tool_error(error),
        }
        .into())
    }
}

fn arguments<T: DeserializeOwned>(args: JsonObject) -> Result<T, ApiError> {
    serde_json::from_value(Value::Object(args)).map_err(|_| ApiError::InvalidArgument)
}

fn tool_error(error: ApiError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(error.body().to_string())])
}

fn bounded_result(mut value: Value) -> CallToolResult {
    let result = CallToolResult::structured(value.clone());
    if fits(&result) {
        return result;
    }
    if value["release"] == "released" {
        value["release"] = json!("withheld");
        value["final_response"] = Value::Null;
        let result = CallToolResult::structured(value);
        if fits(&result) {
            return result;
        }
    }
    if result
        .structured_content
        .as_ref()
        .is_some_and(|value| value.get("artifact_id").is_some())
    {
        return tool_error(ApiError::ContentUnavailable);
    }
    tool_error(ApiError::Internal)
}

fn fits(result: &CallToolResult) -> bool {
    serde_json::to_vec(result).is_ok_and(|bytes| bytes.len() <= OUTPUT_LIMIT)
}

fn tools() -> Vec<Tool> {
    let contract: Value =
        serde_json::from_str(include_str!("../../schema/mcp-schema.json")).expect("tool contract");
    let definitions = contract["$defs"].as_object().expect("tool definitions");
    TOOLS
        .iter()
        .map(|(name, description)| {
            let short = name.strip_prefix("codex_").expect("tool prefix");
            let input = schema(definitions, &format!("{short}_in"));
            let output = schema(definitions, &format!("{short}_out"));
            let mut annotations = ToolAnnotations::new().open_world(false);
            annotations = match *name {
                "codex_submit" | "codex_resume" => annotations
                    .read_only(false)
                    .destructive(true)
                    .idempotent(false)
                    .open_world(true),
                "codex_invalidate_session" => annotations
                    .read_only(false)
                    .destructive(true)
                    .idempotent(true),
                "codex_cancel" => annotations
                    .read_only(false)
                    .destructive(false)
                    .idempotent(true),
                _ => annotations.read_only(true),
            };
            Tool::new(*name, *description, input)
                .with_raw_output_schema(output)
                .with_annotations(annotations)
        })
        .collect()
}

fn schema(definitions: &JsonObject, name: &str) -> Arc<JsonObject> {
    let root = &definitions[name];
    let root = reference(root).map_or(root, |reference| &definitions[reference]);
    let mut object = root.as_object().expect("schema object").clone();
    let mut used = JsonObject::new();
    collect_definitions(root, definitions, &mut used);
    if !used.is_empty() {
        object.insert("$defs".into(), Value::Object(used));
    }
    Arc::new(object)
}

fn reference(value: &Value) -> Option<&str> {
    value.get("$ref")?.as_str()?.strip_prefix("#/$defs/")
}

fn collect_definitions(value: &Value, definitions: &JsonObject, used: &mut JsonObject) {
    if let Some(name) = reference(value)
        && !used.contains_key(name)
    {
        let definition = &definitions[name];
        used.insert(name.into(), definition.clone());
        collect_definitions(definition, definitions, used);
    }
    match value {
        Value::Object(fields) => fields
            .values()
            .for_each(|v| collect_definitions(v, definitions, used)),
        Value::Array(items) => items
            .iter()
            .for_each(|v| collect_definitions(v, definitions, used)),
        _ => {}
    }
}

// rmcp drains outstanding responses after EOF, and a failed response write
// does not close its read side. Signal the job supervisor at either event.
struct Stdio {
    transport: AsyncRwTransport<RoleServer, stdio_input::BoundedLines<Stdin>, Stdout>,
    disconnected: CancellationToken,
}

impl Transport<RoleServer> for Stdio {
    type Error = io::Error;

    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        let sent = self.transport.send(message);
        let disconnected = self.disconnected.clone();
        async move {
            let result = tokio::time::timeout(Duration::from_secs(5), sent)
                .await
                .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
            if result.is_err() {
                disconnected.cancel();
            }
            result
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        let message = self.transport.receive().await;
        if message.is_none() {
            self.disconnected.cancel();
        }
        message
    }

    async fn close(&mut self) -> io::Result<()> {
        self.transport.close().await
    }
}

pub async fn serve(
    name: String,
    resume_enabled: bool,
    invalidate_session_enabled: bool,
    service: Service,
) -> Result<(), &'static str> {
    let disconnected = CancellationToken::new();
    let transport = Stdio {
        transport: AsyncRwTransport::new_server(
            stdio_input::BoundedLines::new(tokio::io::stdin(), INPUT_LIMIT),
            tokio::io::stdout(),
        )
        .with_max_line_length(INPUT_LIMIT),
        disconnected: disconnected.clone(),
    };
    let mcp = McpServer {
        name,
        resume_enabled,
        invalidate_session_enabled,
        client: service.client.clone(),
        tools: tools(),
    };
    let stopping = signal();
    tokio::pin!(stopping);
    let exited = service.exited.clone();
    let (reason, success) = tokio::select! {
        biased;
        _ = exited.cancelled() => (Stop::Storage, false),
        _ = &mut stopping => (Stop::ServerStopped, true),
        _ = disconnected.cancelled() => (Stop::ClientDisconnected, true),
        started = mcp.serve(transport) => match started {
            Ok(running) => tokio::select! {
                biased;
                _ = exited.cancelled() => (Stop::Storage, false),
                _ = &mut stopping => (Stop::ServerStopped, true),
                _ = disconnected.cancelled() => (Stop::ClientDisconnected, true),
                joined = running.waiting() => (Stop::ClientDisconnected, joined.is_ok()),
            },
            Err(_) => (Stop::ClientDisconnected, disconnected.is_cancelled()),
        },
    };
    service
        .shutdown(reason)
        .await
        .map_err(|_| "Job supervisor stopped after a storage or internal failure")?;
    success.then_some(()).ok_or("MCP session failed")
}

#[cfg(all(test, unix))]
pub(super) async fn serve_test(client: Client, stream: tokio::io::DuplexStream) {
    let (read, write) = tokio::io::split(stream);
    let mcp = McpServer {
        name: "mcp-agent-bridge-test".into(),
        resume_enabled: true,
        invalidate_session_enabled: true,
        client,
        tools: tools(),
    };
    let running = mcp
        .serve(AsyncRwTransport::new_server(read, write))
        .await
        .unwrap();
    running.waiting().await.unwrap();
}

async fn signal() {
    #[cfg(unix)]
    {
        if let Ok(mut terminate) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::{OUTPUT_LIMIT, bounded_result, fits};
    use rmcp::model::CallToolResult;
    use serde_json::json;

    #[test]
    fn success_size_limit_counts_structured_and_compatibility_text() {
        let size = |prefix: &str| {
            serde_json::to_vec(&CallToolResult::structured(json!({"test": prefix})))
                .unwrap()
                .len()
        };
        // An escaped quote changes the parity of the serialized result. Plain
        // ASCII grows by exactly two bytes, once in each representation.
        let prefix = ["", "\""]
            .into_iter()
            .find(|prefix| (OUTPUT_LIMIT - size(prefix)).is_multiple_of(2))
            .unwrap();
        let count = (OUTPUT_LIMIT - size(prefix)) / 2;
        let exact = json!({"test": format!("{prefix}{}", "x".repeat(count))});
        assert!(fits(&CallToolResult::structured(exact.clone())));
        assert_eq!(
            serde_json::to_vec(&bounded_result(exact)).unwrap().len(),
            OUTPUT_LIMIT
        );
        let above = json!({"test": format!("{prefix}{}", "x".repeat(count + 1))});
        assert_eq!(bounded_result(above).is_error, Some(true));
    }

    #[test]
    fn escaped_result_at_prompt_scale_is_withheld_when_wire_limit_would_be_exceeded() {
        let text = "\"".repeat(crate::executor::MAX_RESULT_BYTES);
        let response = bounded_result(json!({"release": "released", "final_response": text}));
        assert_eq!(response.is_error, Some(false));
        let structured = response.structured_content.as_ref().unwrap();
        assert_eq!(structured["release"], "withheld");
        assert!(structured["final_response"].is_null());
        assert!(fits(&response));
    }
}
