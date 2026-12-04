//! Local stdio MCP and action-CLI bridge.

use std::fmt::Write as _;
use std::io::{BufRead, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Runtime connection configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeConfig {
    pub agent_id: String,
    pub server_url: String,
    pub auth_token: String,
}

/// Errors produced by protocol, configuration, and local HTTP operations.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    #[error("invalid bridge configuration: {0}")]
    Config(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("URL error: {0}")]
    Url(#[from] url::ParseError),
    #[error("local API returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("local bridge supports HTTP loopback URLs only")]
    HttpsUnsupported,
}

/// Backend used by MCP and action requests.
pub trait ToolBackend {
    fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, BridgeError>;
}

/// Local HTTP backend for bridge tools.
#[derive(Clone, Debug)]
pub struct HttpToolBackend {
    config: BridgeConfig,
}

impl HttpToolBackend {
    pub fn new(config: BridgeConfig) -> Result<Self, BridgeError> {
        if config.agent_id.trim().is_empty() {
            return Err(BridgeError::Config("agent id is required".to_owned()));
        }
        let url = Url::parse(&config.server_url)?;
        if url.scheme() != "http" {
            return Err(BridgeError::HttpsUnsupported);
        }
        let host = url
            .host()
            .ok_or_else(|| BridgeError::Config("server URL is missing a host".to_owned()))?;
        let is_loopback = match host {
            url::Host::Ipv4(address) => address.is_loopback(),
            url::Host::Ipv6(address) => address.is_loopback(),
            url::Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        };
        if !is_loopback {
            return Err(BridgeError::Config(
                "server URL must use a loopback host".to_owned(),
            ));
        }
        if config.auth_token.trim().is_empty() {
            return Err(BridgeError::Config(
                "bridge capability token is required".to_owned(),
            ));
        }
        Ok(Self { config })
    }

    fn agent_path(&self, suffix: &str) -> String {
        format!("/api/bridge/agents/{}{}", self.config.agent_id, suffix)
    }

    fn request_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, BridgeError> {
        let base = Url::parse(&self.config.server_url)?;
        if base.scheme() != "http" {
            return Err(BridgeError::HttpsUnsupported);
        }
        let host = base
            .host_str()
            .ok_or_else(|| BridgeError::Config("server URL is missing a host".to_owned()))?;
        let port = base
            .port_or_known_default()
            .ok_or_else(|| BridgeError::Config("server URL is missing a port".to_owned()))?;
        let authority = http_authority(&base, port)?;
        let base_path = base.path().trim_end_matches('/');
        let target = format!("{base_path}{path}");
        let body_bytes = body
            .map(serde_json::to_vec)
            .transpose()?
            .unwrap_or_default();

        let mut request = String::new();
        write!(
            request,
            "{method} {target} HTTP/1.1\r\nHost: {authority}\r\nAccept: application/json\r\nConnection: close\r\n"
        )
        .expect("write to string");
        if !self.config.auth_token.is_empty() {
            write!(
                request,
                "Authorization: Bearer {}\r\n",
                self.config.auth_token
            )
            .expect("write to string");
        }
        if body.is_some() {
            write!(
                request,
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body_bytes.len()
            )
            .expect("write to string");
        }
        request.push_str("\r\n");

        let mut stream = TcpStream::connect((host, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        stream.write_all(request.as_bytes())?;
        stream.write_all(&body_bytes)?;
        stream.flush()?;

        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        parse_http_json(&response)
    }
}

fn http_authority(url: &Url, port: u16) -> Result<String, BridgeError> {
    match url
        .host()
        .ok_or_else(|| BridgeError::Config("server URL is missing a host".to_owned()))?
    {
        url::Host::Ipv6(address) => Ok(format!("[{address}]:{port}")),
        url::Host::Ipv4(address) => Ok(format!("{address}:{port}")),
        url::Host::Domain(domain) => Ok(format!("{domain}:{port}")),
    }
}

impl ToolBackend for HttpToolBackend {
    fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, BridgeError> {
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        match name {
            "send_message" => {
                let content = required_string(&arguments, "content")?;
                let target = optional_string(&arguments, "target").unwrap_or_default();
                self.request_json(
                    "POST",
                    &self.agent_path("/messages"),
                    Some(&json!({"target": target, "content": content})),
                )
            }
            "check_messages" => {
                let limit = optional_i64(&arguments, "limit").unwrap_or(50);
                self.request_json(
                    "GET",
                    &format!(
                        "{}?limit={}",
                        self.agent_path("/inbox"),
                        limit.clamp(1, 200)
                    ),
                    None,
                )
            }
            "read_history" => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                if let Some(channel) = optional_string(&arguments, "channel") {
                    query.append_pair("channel", &channel);
                }
                query.append_pair(
                    "limit",
                    &optional_i64(&arguments, "limit")
                        .unwrap_or(50)
                        .clamp(1, 200)
                        .to_string(),
                );
                if let Some(before) = optional_i64(&arguments, "before") {
                    query.append_pair("before", &before.to_string());
                }
                if let Some(after) = optional_i64(&arguments, "after") {
                    query.append_pair("after", &after.to_string());
                }
                self.request_json(
                    "GET",
                    &format!("{}?{}", self.agent_path("/history"), query.finish()),
                    None,
                )
            }
            "list_tasks" => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                if let Some(channel) = optional_string(&arguments, "channel") {
                    query.append_pair("channel", &channel);
                }
                if let Some(status) = optional_string(&arguments, "status") {
                    query.append_pair("status", &status);
                }
                let query = query.finish();
                let suffix = if query.is_empty() {
                    String::new()
                } else {
                    format!("?{query}")
                };
                self.request_json(
                    "GET",
                    &format!("{}{}", self.agent_path("/tasks"), suffix),
                    None,
                )
            }
            "create_tasks" => {
                let tasks = required_array(&arguments, "tasks")?;
                self.request_json(
                    "POST",
                    &self.agent_path("/tasks"),
                    Some(&json!({
                        "channel": optional_string(&arguments, "channel").unwrap_or_default(),
                        "tasks": tasks
                    })),
                )
            }
            "claim_tasks" => {
                let mut body = serde_json::Map::new();
                body.insert(
                    "channel".to_owned(),
                    Value::String(optional_string(&arguments, "channel").unwrap_or_default()),
                );
                copy_optional(&arguments, &mut body, "task_numbers", &["taskNumbers"]);
                copy_optional(&arguments, &mut body, "message_ids", &["messageIds"]);
                self.request_json(
                    "POST",
                    &self.agent_path("/tasks/claim"),
                    Some(&Value::Object(body)),
                )
            }
            "unclaim_task" => self.request_json(
                "POST",
                &self.agent_path("/tasks/unclaim"),
                Some(&json!({
                    "channel": optional_string(&arguments, "channel").unwrap_or_default(),
                    "task_number": required_i64(&arguments, "task_number", &["taskNumber"])?
                })),
            ),
            "update_task_status" => {
                let mut body = serde_json::Map::new();
                body.insert(
                    "channel".to_owned(),
                    Value::String(optional_string(&arguments, "channel").unwrap_or_default()),
                );
                body.insert(
                    "task_number".to_owned(),
                    Value::Number(required_i64(&arguments, "task_number", &["taskNumber"])?.into()),
                );
                body.insert(
                    "status".to_owned(),
                    Value::String(required_string(&arguments, "status")?),
                );
                copy_optional(&arguments, &mut body, "progress", &[]);
                self.request_json(
                    "POST",
                    &self.agent_path("/tasks/update-status"),
                    Some(&Value::Object(body)),
                )
            }
            "add_task_dependency" => self.request_json(
                "POST",
                &self.agent_path("/tasks/dependencies"),
                Some(&json!({
                    "channel": optional_string(&arguments, "channel").unwrap_or_default(),
                    "task_number": required_i64(&arguments, "task_number", &["taskNumber"])?,
                    "depends_on": required_i64(&arguments, "depends_on", &["dependsOn"])?
                })),
            ),
            "get_task_dependencies" => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                if let Some(channel) = optional_string(&arguments, "channel") {
                    query.append_pair("channel", &channel);
                }
                query.append_pair(
                    "task_number",
                    &required_i64(&arguments, "task_number", &["taskNumber"])?.to_string(),
                );
                self.request_json(
                    "GET",
                    &format!(
                        "{}?{}",
                        self.agent_path("/tasks/dependencies"),
                        query.finish()
                    ),
                    None,
                )
            }
            "set_working_state" => {
                let summary = required_string(&arguments, "summary")?;
                let mut body = serde_json::Map::new();
                body.insert("summary".to_owned(), Value::String(summary));
                copy_optional(
                    &arguments,
                    &mut body,
                    "channelName",
                    &["channel_name", "channel"],
                );
                copy_optional(&arguments, &mut body, "taskNumber", &["task_number"]);
                copy_optional(&arguments, &mut body, "nextStepHint", &["next_step_hint"]);
                self.request_json(
                    "POST",
                    &self.agent_path("/working"),
                    Some(&Value::Object(body)),
                )
            }
            "get_working_state" => self.request_json("GET", &self.agent_path("/working"), None),
            "clear_working_state" => {
                self.request_json("POST", &self.agent_path("/working/clear"), Some(&json!({})))
            }
            "self_status" => self.request_json("GET", &self.agent_path("/self/status"), None),
            "fork_thread" => {
                let mut body = serde_json::Map::new();
                copy_optional(&arguments, &mut body, "reason", &[]);
                self.request_json(
                    "POST",
                    &self.agent_path("/self/fork"),
                    Some(&Value::Object(body)),
                )
            }
            "doctor_machine" => self.request_json("GET", &self.agent_path("/doctor"), None),
            "work_dispatch" => {
                let mut body = serde_json::Map::new();
                body.insert(
                    "runtime".to_owned(),
                    Value::String(required_string(&arguments, "runtime")?),
                );
                body.insert(
                    "dir".to_owned(),
                    Value::String(required_string(&arguments, "dir")?),
                );
                body.insert(
                    "brief".to_owned(),
                    Value::String(required_string(&arguments, "brief")?),
                );
                copy_optional(&arguments, &mut body, "source", &[]);
                copy_optional(&arguments, &mut body, "model", &[]);
                copy_optional(&arguments, &mut body, "session", &[]);
                copy_optional(
                    &arguments,
                    &mut body,
                    "permission_mode",
                    &["permissionMode"],
                );
                self.request_json(
                    "POST",
                    &self.agent_path("/work/dispatch"),
                    Some(&Value::Object(body)),
                )
            }
            "work_list" => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                append_optional_query(&arguments, &mut query, "status", &[]);
                if let Some(limit) = optional_i64(&arguments, "limit") {
                    query.append_pair("limit", &limit.clamp(1, 200).to_string());
                }
                let query = query.finish();
                let suffix = if query.is_empty() {
                    String::new()
                } else {
                    format!("?{query}")
                };
                self.request_json(
                    "GET",
                    &format!("{}{}", self.agent_path("/work"), suffix),
                    None,
                )
            }
            "work_cancel" => {
                let id = required_string_alias(&arguments, "id", &["dispatch_id", "dispatchId"])?;
                self.request_json(
                    "POST",
                    &self.agent_path(&format!("/work/{id}/cancel")),
                    Some(&json!({})),
                )
            }
            "channel_list" => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                append_optional_query(&arguments, &mut query, "scope", &[]);
                append_optional_query(&arguments, &mut query, "q", &["query"]);
                let query = query.finish();
                let suffix = if query.is_empty() {
                    String::new()
                } else {
                    format!("?{query}")
                };
                self.request_json(
                    "GET",
                    &format!("{}{}", self.agent_path("/channels"), suffix),
                    None,
                )
            }
            "channel_create" => {
                let mut body = serde_json::Map::new();
                body.insert(
                    "name".to_owned(),
                    Value::String(required_string(&arguments, "name")?),
                );
                copy_optional(&arguments, &mut body, "description", &[]);
                copy_optional(&arguments, &mut body, "goal", &[]);
                copy_optional(
                    &arguments,
                    &mut body,
                    "idempotency_key",
                    &["idempotencyKey"],
                );
                copy_optional(
                    &arguments,
                    &mut body,
                    "source_channel_id",
                    &["sourceChannelId"],
                );
                copy_optional(
                    &arguments,
                    &mut body,
                    "source_session_id",
                    &["sourceSessionId"],
                );
                self.request_json(
                    "POST",
                    &self.agent_path("/channels"),
                    Some(&Value::Object(body)),
                )
            }
            "agent_list" => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                append_optional_query(&arguments, &mut query, "channel", &["channel_id"]);
                append_optional_query(&arguments, &mut query, "status", &[]);
                append_optional_query(&arguments, &mut query, "q", &["query"]);
                let query = query.finish();
                let suffix = if query.is_empty() {
                    String::new()
                } else {
                    format!("?{query}")
                };
                self.request_json(
                    "GET",
                    &format!("{}{}", self.agent_path("/agents"), suffix),
                    None,
                )
            }
            "agent_create" => {
                let mut body = serde_json::Map::new();
                body.insert(
                    "name".to_owned(),
                    Value::String(required_string(&arguments, "name")?),
                );
                copy_optional(&arguments, &mut body, "description", &[]);
                copy_optional(&arguments, &mut body, "instructions", &[]);
                copy_optional(&arguments, &mut body, "runtime", &[]);
                copy_optional(&arguments, &mut body, "model", &[]);
                copy_optional(&arguments, &mut body, "channel", &["channel_id"]);
                copy_optional(&arguments, &mut body, "role", &[]);
                copy_optional(
                    &arguments,
                    &mut body,
                    "idempotency_key",
                    &["idempotencyKey"],
                );
                copy_optional(
                    &arguments,
                    &mut body,
                    "source_channel_id",
                    &["sourceChannelId"],
                );
                copy_optional(
                    &arguments,
                    &mut body,
                    "source_session_id",
                    &["sourceSessionId"],
                );
                self.request_json(
                    "POST",
                    &self.agent_path("/agents"),
                    Some(&Value::Object(body)),
                )
            }
            "channel_join_agent" => {
                let mut body = serde_json::Map::new();
                body.insert(
                    "channel".to_owned(),
                    Value::String(required_string_alias(
                        &arguments,
                        "channel",
                        &["channel_id", "target"],
                    )?),
                );
                body.insert(
                    "agent_id".to_owned(),
                    Value::String(required_string_alias(
                        &arguments,
                        "agent_id",
                        &["agent", "member_agent_id"],
                    )?),
                );
                copy_optional(&arguments, &mut body, "role", &[]);
                copy_optional(
                    &arguments,
                    &mut body,
                    "idempotency_key",
                    &["idempotencyKey"],
                );
                copy_optional(
                    &arguments,
                    &mut body,
                    "source_channel_id",
                    &["sourceChannelId"],
                );
                copy_optional(
                    &arguments,
                    &mut body,
                    "source_session_id",
                    &["sourceSessionId"],
                );
                self.request_json(
                    "POST",
                    &self.agent_path("/channels/join-agent"),
                    Some(&Value::Object(body)),
                )
            }
            "memory_index_list" => {
                let query = memory_scope_query(&arguments, "scope", "channel_id")?;
                self.request_json(
                    "GET",
                    &format!("{}?{query}", self.agent_path("/memory/index")),
                    None,
                )
            }
            "memory_read" => {
                let mut query = memory_scope_serializer(&arguments, "scope", "channel_id")?;
                query.append_pair("type", &required_string(&arguments, "type")?);
                query.append_pair("topic", &required_string(&arguments, "topic")?);
                self.request_json(
                    "GET",
                    &format!("{}?{}", self.agent_path("/memory/topic"), query.finish()),
                    None,
                )
            }
            "memory_write" => {
                let mut body = serde_json::Map::new();
                body.insert(
                    "scope".to_owned(),
                    Value::String(
                        optional_string(&arguments, "scope").unwrap_or_else(|| "agent".to_owned()),
                    ),
                );
                copy_optional(&arguments, &mut body, "channel_id", &["channelId"]);
                for key in ["type", "topic", "description", "body"] {
                    body.insert(
                        key.to_owned(),
                        Value::String(required_string(&arguments, key)?),
                    );
                }
                copy_optional(&arguments, &mut body, "if_version", &["ifVersion"]);
                self.request_json(
                    "POST",
                    &self.agent_path("/memory/topic"),
                    Some(&Value::Object(body)),
                )
            }
            "memory_move" => {
                let mut body = serde_json::Map::new();
                for key in ["from_scope", "to_scope", "type", "topic"] {
                    body.insert(
                        key.to_owned(),
                        Value::String(required_string(&arguments, key)?),
                    );
                }
                copy_optional(&arguments, &mut body, "from_channel_id", &["fromChannelId"]);
                copy_optional(&arguments, &mut body, "to_channel_id", &["toChannelId"]);
                self.request_json(
                    "POST",
                    &self.agent_path("/memory/move"),
                    Some(&Value::Object(body)),
                )
            }
            _ => Err(BridgeError::Config(format!("unsupported tool: {name}"))),
        }
    }
}

/// Handles one JSON-RPC request. Notifications return `None`.
pub fn handle_mcp_request(backend: &dyn ToolBackend, request: Value) -> Option<Value> {
    let id = request.get("id").cloned()?;
    let method = request.get("method").and_then(Value::as_str)?;
    let response = match method {
        "initialize" => json!({
            "protocolVersion": request
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(MCP_PROTOCOL_VERSION),
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "chat", "version": env!("CARGO_PKG_VERSION")}
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": tool_definitions()}),
        "tools/call" => {
            let name = request
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = request
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            return Some(match backend.call_tool(name, &arguments) {
                Ok(value) => rpc_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": render_tool_value(&value)}],
                        "structuredContent": value,
                        "isError": false
                    }),
                ),
                Err(error) => rpc_result(
                    id,
                    json!({
                        "content": [{"type": "text", "text": error.to_string()}],
                        "isError": true
                    }),
                ),
            });
        }
        _ => return Some(rpc_error(id, -32601, "method not found")),
    };
    Some(rpc_result(id, response))
}

/// Runs the newline-delimited stdio MCP transport.
pub fn run_stdio(
    backend: &dyn ToolBackend,
    input: impl BufRead,
    mut output: impl Write,
) -> Result<(), BridgeError> {
    for line in input.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                serde_json::to_writer(
                    &mut output,
                    &rpc_error(Value::Null, -32700, &error.to_string()),
                )?;
                output.write_all(b"\n")?;
                output.flush()?;
                continue;
            }
        };
        if let Some(response) = handle_mcp_request(backend, request) {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    Ok(())
}

/// Loads the workspace action configuration generated by `cocli-bridge-config`.
pub fn load_action_config(path: &Path) -> Result<BridgeConfig, BridgeError> {
    #[derive(Deserialize)]
    struct ActionConfig {
        agent_id: String,
        server_url: String,
        token_path: String,
    }
    let raw = std::fs::read(path)?;
    let config: ActionConfig = serde_json::from_slice(&raw)?;
    let auth_token = std::fs::read_to_string(config.token_path)
        .unwrap_or_default()
        .trim()
        .to_owned();
    Ok(BridgeConfig {
        agent_id: config.agent_id,
        server_url: config.server_url,
        auth_token,
    })
}

/// Executes the base local action CLI and returns a JSON envelope.
pub fn run_action(backend: &dyn ToolBackend, args: &[String]) -> Value {
    match parse_action(args).and_then(|(action, tool, payload)| {
        backend.call_tool(tool, &payload).map(|data| (action, data))
    }) {
        Ok((action, data)) => json!({
            "ok": true,
            "action": action,
            "text": render_tool_value(&data),
            "data": data
        }),
        Err(error) => json!({
            "ok": false,
            "code": "action_failed",
            "message": error.to_string(),
            "retryable": false
        }),
    }
}

fn parse_action(args: &[String]) -> Result<(String, &'static str, Value), BridgeError> {
    let mut args = args;
    if args.first().map(String::as_str) == Some("action") {
        args = &args[1..];
    }
    if args.is_empty() {
        return Err(BridgeError::Config("missing action".to_owned()));
    }
    if args[0].contains('.') {
        let payload = flag_value(args, "--json")
            .map(|value| serde_json::from_str(&value))
            .transpose()?
            .unwrap_or_else(|| json!({}));
        return match args[0].as_str() {
            "message.send" => Ok(("message.send".to_owned(), "send_message", payload)),
            "message.check" | "message.digest" => Ok((args[0].clone(), "check_messages", payload)),
            "message.history" => Ok(("message.history".to_owned(), "read_history", payload)),
            "task.list" => Ok(("task.list".to_owned(), "list_tasks", payload)),
            "task.create" => Ok(("task.create".to_owned(), "create_tasks", payload)),
            "task.claim" => Ok(("task.claim".to_owned(), "claim_tasks", payload)),
            "task.unclaim" => Ok(("task.unclaim".to_owned(), "unclaim_task", payload)),
            "task.update_status" => Ok((args[0].clone(), "update_task_status", payload)),
            "task.add_dependency" => Ok((args[0].clone(), "add_task_dependency", payload)),
            "task.get_dependencies" => Ok((args[0].clone(), "get_task_dependencies", payload)),
            "memory.list" | "memory.index_list" => {
                Ok((args[0].clone(), "memory_index_list", payload))
            }
            "memory.read" => Ok((args[0].clone(), "memory_read", payload)),
            "memory.write" => Ok((args[0].clone(), "memory_write", payload)),
            "memory.move" => Ok((args[0].clone(), "memory_move", payload)),
            "channel.list" => Ok((args[0].clone(), "channel_list", payload)),
            "channel.create" => Ok((args[0].clone(), "channel_create", payload)),
            "channel.join_agent" => Ok((args[0].clone(), "channel_join_agent", payload)),
            "agent.list" => Ok((args[0].clone(), "agent_list", payload)),
            "agent.create" => Ok((args[0].clone(), "agent_create", payload)),
            "self.set_working_state" => Ok((args[0].clone(), "set_working_state", payload)),
            "self.get_working_state" => Ok((args[0].clone(), "get_working_state", payload)),
            "self.clear_working_state" => Ok((args[0].clone(), "clear_working_state", payload)),
            "doctor.run" => Ok(("doctor.run".to_owned(), "doctor_machine", payload)),
            "work.dispatch" => Ok(("work.dispatch".to_owned(), "work_dispatch", payload)),
            "work.list" => Ok(("work.list".to_owned(), "work_list", payload)),
            "work.cancel" => Ok(("work.cancel".to_owned(), "work_cancel", payload)),
            other => Err(BridgeError::Config(format!("unsupported action: {other}"))),
        };
    }
    if args.len() < 2 {
        return Err(BridgeError::Config(
            "action requires a domain and verb".to_owned(),
        ));
    }
    let domain = args[0].as_str();
    let verb = args[1].replace('_', "-");
    let rest = &args[2..];
    match (domain, verb.as_str()) {
        ("message", "send") => Ok((
            "message.send".to_owned(),
            "send_message",
            json!({
                "target": flag_value(rest, "--target").unwrap_or_default(),
                "content": required_flag(rest, "--content")?
            }),
        )),
        ("message", "check") | ("message", "digest") => Ok((
            format!("message.{verb}"),
            "check_messages",
            json!({"limit": numeric_flag(rest, "--limit").unwrap_or(50)}),
        )),
        ("message", "history") => Ok((
            "message.history".to_owned(),
            "read_history",
            json!({
                "channel": flag_value(rest, "--target")
                    .or_else(|| flag_value(rest, "--channel"))
                    .unwrap_or_default(),
                "limit": numeric_flag(rest, "--limit").unwrap_or(50),
                "before": numeric_flag(rest, "--before"),
                "after": numeric_flag(rest, "--after")
            }),
        )),
        ("task", "list") => Ok((
            "task.list".to_owned(),
            "list_tasks",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "status": flag_value(rest, "--status").unwrap_or_else(|| "all".to_owned())
            }),
        )),
        ("task", "create") => Ok((
            "task.create".to_owned(),
            "create_tasks",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "tasks": [{"title": required_flag(rest, "--title")?}]
            }),
        )),
        ("task", "claim") => Ok((
            "task.claim".to_owned(),
            "claim_tasks",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "task_numbers": numeric_list_flag(rest, "--task-numbers")?,
                "message_ids": string_list_flag(rest, "--message-ids")
            }),
        )),
        ("task", "unclaim") => Ok((
            "task.unclaim".to_owned(),
            "unclaim_task",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "task_number": required_numeric_flag(rest, "--task-number")?
            }),
        )),
        ("task", "update-status") => Ok((
            "task.update_status".to_owned(),
            "update_task_status",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "task_number": required_numeric_flag(rest, "--task-number")?,
                "status": required_flag(rest, "--status")?,
                "progress": flag_value(rest, "--progress")
            }),
        )),
        ("task", "add-dependency") => Ok((
            "task.add_dependency".to_owned(),
            "add_task_dependency",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "task_number": required_numeric_flag(rest, "--task-number")?,
                "depends_on": required_numeric_flag(rest, "--depends-on")?
            }),
        )),
        ("task", "get-dependencies") => Ok((
            "task.get_dependencies".to_owned(),
            "get_task_dependencies",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "task_number": required_numeric_flag(rest, "--task-number")?
            }),
        )),
        ("memory", "list") | ("memory", "index-list") => Ok((
            "memory.list".to_owned(),
            "memory_index_list",
            json!({
                "scope": flag_value(rest, "--scope").unwrap_or_else(|| "agent".to_owned()),
                "channel_id": flag_value(rest, "--channel-id")
            }),
        )),
        ("memory", "read") => Ok((
            "memory.read".to_owned(),
            "memory_read",
            json!({
                "scope": flag_value(rest, "--scope").unwrap_or_else(|| "agent".to_owned()),
                "channel_id": flag_value(rest, "--channel-id"),
                "type": required_flag(rest, "--type")?,
                "topic": required_flag(rest, "--topic")?
            }),
        )),
        ("memory", "write") => Ok((
            "memory.write".to_owned(),
            "memory_write",
            json!({
                "scope": flag_value(rest, "--scope").unwrap_or_else(|| "agent".to_owned()),
                "channel_id": flag_value(rest, "--channel-id"),
                "type": required_flag(rest, "--type")?,
                "topic": required_flag(rest, "--topic")?,
                "description": required_flag(rest, "--description")?,
                "body": flag_value(rest, "--body")
                    .or_else(|| flag_value(rest, "--content"))
                    .ok_or_else(|| BridgeError::Config("--body is required".to_owned()))?,
                "if_version": numeric_flag(rest, "--if-version")
            }),
        )),
        ("memory", "move") => Ok((
            "memory.move".to_owned(),
            "memory_move",
            json!({
                "from_scope": required_flag(rest, "--from-scope")?,
                "from_channel_id": flag_value(rest, "--from-channel-id"),
                "to_scope": required_flag(rest, "--to-scope")?,
                "to_channel_id": flag_value(rest, "--to-channel-id"),
                "type": required_flag(rest, "--type")?,
                "topic": required_flag(rest, "--topic")?
            }),
        )),
        ("channel", "list") => Ok((
            "channel.list".to_owned(),
            "channel_list",
            json!({
                "scope": flag_value(rest, "--scope"),
                "q": flag_value(rest, "--query").or_else(|| flag_value(rest, "--q"))
            }),
        )),
        ("channel", "create") => Ok((
            "channel.create".to_owned(),
            "channel_create",
            json!({
                "name": required_flag(rest, "--name")?,
                "description": flag_value(rest, "--description"),
                "goal": flag_value(rest, "--goal"),
                "idempotency_key": flag_value(rest, "--idempotency-key"),
                "source_channel_id": flag_value(rest, "--source-channel-id"),
                "source_session_id": flag_value(rest, "--source-session-id")
            }),
        )),
        ("channel", "join-agent") => Ok((
            "channel.join_agent".to_owned(),
            "channel_join_agent",
            json!({
                "channel": required_flag(rest, "--channel")?,
                "agent_id": required_flag(rest, "--agent-id")?,
                "role": flag_value(rest, "--role"),
                "idempotency_key": flag_value(rest, "--idempotency-key"),
                "source_channel_id": flag_value(rest, "--source-channel-id"),
                "source_session_id": flag_value(rest, "--source-session-id")
            }),
        )),
        ("agent", "list") => Ok((
            "agent.list".to_owned(),
            "agent_list",
            json!({
                "channel": flag_value(rest, "--channel").or_else(|| flag_value(rest, "--channel-id")),
                "status": flag_value(rest, "--status"),
                "q": flag_value(rest, "--query").or_else(|| flag_value(rest, "--q"))
            }),
        )),
        ("agent", "create") => Ok((
            "agent.create".to_owned(),
            "agent_create",
            json!({
                "name": required_flag(rest, "--name")?,
                "description": flag_value(rest, "--description"),
                "instructions": flag_value(rest, "--instructions"),
                "runtime": flag_value(rest, "--runtime"),
                "model": flag_value(rest, "--model"),
                "channel": flag_value(rest, "--channel").or_else(|| flag_value(rest, "--channel-id")),
                "role": flag_value(rest, "--role"),
                "idempotency_key": flag_value(rest, "--idempotency-key"),
                "source_channel_id": flag_value(rest, "--source-channel-id"),
                "source_session_id": flag_value(rest, "--source-session-id")
            }),
        )),
        ("self", "set-work") => Ok((
            "self.set_working_state".to_owned(),
            "set_working_state",
            json!({
                "summary": required_flag(rest, "--summary")?,
                "channelName": flag_value(rest, "--channel").unwrap_or_default(),
                "taskNumber": numeric_flag(rest, "--task-number"),
                "nextStepHint": flag_value(rest, "--next-step-hint")
                    .or_else(|| flag_value(rest, "--next-step"))
                    .unwrap_or_default()
            }),
        )),
        ("self", "get-work") => Ok((
            "self.get_working_state".to_owned(),
            "get_working_state",
            json!({}),
        )),
        ("self", "clear-work") => Ok((
            "self.clear_working_state".to_owned(),
            "clear_working_state",
            json!({}),
        )),
        ("self", "status") => Ok(("self.status".to_owned(), "self_status", json!({}))),
        ("self", "fork") => Ok((
            "self.fork".to_owned(),
            "fork_thread",
            json!({
                "reason": flag_value(rest, "--reason").unwrap_or_default()
            }),
        )),
        ("doctor", "run") => Ok(("doctor.run".to_owned(), "doctor_machine", json!({}))),
        ("work", "dispatch") => Ok((
            "work.dispatch".to_owned(),
            "work_dispatch",
            json!({
                "runtime": required_flag(rest, "--runtime")?,
                "dir": required_flag(rest, "--dir")?,
                "brief": required_flag(rest, "--brief")?,
                "source": flag_value(rest, "--source"),
                "model": flag_value(rest, "--model"),
                "session": flag_value(rest, "--session"),
                "permission_mode": flag_value(rest, "--permission-mode")
            }),
        )),
        ("work", "list") => Ok((
            "work.list".to_owned(),
            "work_list",
            json!({
                "status": flag_value(rest, "--status"),
                "limit": numeric_flag(rest, "--limit")
            }),
        )),
        ("work", "cancel") => Ok((
            "work.cancel".to_owned(),
            "work_cancel",
            json!({
                "id": required_flag(rest, "--id")?
            }),
        )),
        _ => Err(BridgeError::Config(format!(
            "unsupported action: {domain}.{verb}"
        ))),
    }
}

fn tool_definitions() -> Vec<Value> {
    vec![
        tool(
            "send_message",
            "Send a message to a local cocli channel.",
            json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "Optional channel UUID or #name; defaults to the agent channel."},
                    "content": {"type": "string"}
                },
                "required": ["content"]
            }),
        ),
        tool(
            "check_messages",
            "Consume unread messages from the agent's local channel.",
            json!({
                "type": "object",
                "properties": {"limit": {"type": "integer", "minimum": 1, "maximum": 200}}
            }),
        ),
        tool(
            "read_history",
            "Read paginated local channel history.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200},
                    "before": {"type": "integer"},
                    "after": {"type": "integer"}
                }
            }),
        ),
        tool(
            "list_tasks",
            "List local tasks in a channel.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string", "description": "Optional channel UUID or #name; defaults to the agent channel."},
                    "status": {"type": "string", "enum": ["todo", "in_progress", "in_review", "done", "all"]}
                }
            }),
        ),
        tool(
            "create_tasks",
            "Create one or more local tasks.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string"},
                    "tasks": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {"title": {"type": "string"}},
                            "required": ["title"]
                        }
                    }
                },
                "required": ["tasks"]
            }),
        ),
        tool(
            "claim_tasks",
            "Claim local tasks by task number or full source-message UUID.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string"},
                    "task_numbers": {"type": "array", "items": {"type": "integer"}},
                    "message_ids": {"type": "array", "items": {"type": "string"}}
                }
            }),
        ),
        tool(
            "unclaim_task",
            "Release one task currently claimed by this agent.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string"},
                    "task_number": {"type": "integer"}
                },
                "required": ["task_number"]
            }),
        ),
        tool(
            "update_task_status",
            "Update the status and optional progress of a local task.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string"},
                    "task_number": {"type": "integer"},
                    "status": {"type": "string", "enum": ["todo", "in_progress", "in_review", "done"]},
                    "progress": {"type": "string"}
                },
                "required": ["task_number", "status"]
            }),
        ),
        tool(
            "add_task_dependency",
            "Make one task depend on another completed task.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string"},
                    "task_number": {"type": "integer"},
                    "depends_on": {"type": "integer"}
                },
                "required": ["task_number", "depends_on"]
            }),
        ),
        tool(
            "get_task_dependencies",
            "List task numbers that must complete before a local task can be claimed.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string"},
                    "task_number": {"type": "integer"}
                },
                "required": ["task_number"]
            }),
        ),
        tool(
            "memory_index_list",
            "Read the L1 agent-private or L2 channel-shared memory index.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "enum": ["agent", "channel"], "default": "agent"},
                    "channel_id": {"type": "string"}
                }
            }),
        ),
        tool(
            "memory_read",
            "Read one typed durable memory topic.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "enum": ["agent", "channel"], "default": "agent"},
                    "channel_id": {"type": "string"},
                    "type": {"type": "string", "enum": ["user", "feedback", "project", "reference"]},
                    "topic": {"type": "string"}
                },
                "required": ["type", "topic"]
            }),
        ),
        tool(
            "memory_write",
            "Save or update one durable memory topic and regenerate its index atomically.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "enum": ["agent", "channel"], "default": "agent"},
                    "channel_id": {"type": "string"},
                    "type": {"type": "string", "enum": ["user", "feedback", "project", "reference"]},
                    "topic": {"type": "string"},
                    "description": {"type": "string", "maxLength": 150},
                    "body": {"type": "string"},
                    "if_version": {"type": "integer", "minimum": 1}
                },
                "required": ["type", "topic", "description", "body"]
            }),
        ),
        tool(
            "memory_move",
            "Move a memory topic between agent-private and channel-shared namespaces.",
            json!({
                "type": "object",
                "properties": {
                    "from_scope": {"type": "string", "enum": ["agent", "channel"]},
                    "from_channel_id": {"type": "string"},
                    "to_scope": {"type": "string", "enum": ["agent", "channel"]},
                    "to_channel_id": {"type": "string"},
                    "type": {"type": "string", "enum": ["user", "feedback", "project", "reference"]},
                    "topic": {"type": "string"}
                },
                "required": ["from_scope", "to_scope", "type", "topic"]
            }),
        ),
        tool(
            "channel_list",
            "List channels visible to this persistent agent.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {"type": "string", "enum": ["member", "all"], "description": "Defaults to channels where this agent is a member."},
                    "q": {"type": "string", "description": "Optional name/description search."}
                }
            }),
        ),
        tool(
            "channel_create",
            "Create a persistent channel for organizing work.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "description": {"type": "string"},
                    "goal": {"type": "string"},
                    "idempotency_key": {"type": "string"},
                    "source_channel_id": {"type": "string"},
                    "source_session_id": {"type": "string"}
                },
                "required": ["name"]
            }),
        ),
        tool(
            "agent_list",
            "List persistent agents visible to this agent.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string", "description": "Optional channel UUID or #name filter."},
                    "status": {"type": "string"},
                    "q": {"type": "string", "description": "Optional name/description search."}
                }
            }),
        ),
        tool(
            "agent_create",
            "Create a persistent agent that can participate in channels.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "description": {"type": "string"},
                    "instructions": {"type": "string"},
                    "runtime": {"type": "string"},
                    "model": {"type": "string"},
                    "channel": {"type": "string", "description": "Optional channel UUID or #name to join after creation."},
                    "role": {"type": "string", "description": "Optional role within the joined channel."},
                    "idempotency_key": {"type": "string"},
                    "source_channel_id": {"type": "string"},
                    "source_session_id": {"type": "string"}
                },
                "required": ["name"]
            }),
        ),
        tool(
            "channel_join_agent",
            "Add an existing persistent agent to a channel.",
            json!({
                "type": "object",
                "properties": {
                    "channel": {"type": "string", "description": "Channel UUID or #name."},
                    "agent_id": {"type": "string"},
                    "role": {"type": "string"},
                    "idempotency_key": {"type": "string"},
                    "source_channel_id": {"type": "string"},
                    "source_session_id": {"type": "string"}
                },
                "required": ["channel", "agent_id"]
            }),
        ),
        tool(
            "set_working_state",
            "Persist the agent's current work anchor.",
            json!({
                "type": "object",
                "properties": {
                    "summary": {"type": "string"},
                    "channelName": {"type": "string"},
                    "taskNumber": {"type": "integer"},
                    "nextStepHint": {"type": "string"}
                },
                "required": ["summary"]
            }),
        ),
        tool(
            "get_working_state",
            "Read the agent's current work anchor.",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            "clear_working_state",
            "Clear the agent's current work anchor.",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            "self_status",
            "Inspect this agent's current runtime session status, context pressure, and persisted session bindings.",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            "fork_thread",
            "Fork or reset this agent's runtime session thread. Prefix reason with 'context_reset:' to rotate to a completely fresh session without cloned history.",
            json!({
                "type": "object",
                "properties": {
                    "reason": {"type": "string", "description": "Optional reason for forking or resetting (prefix with 'context_reset:' for a clean context reset)."}
                }
            }),
        ),
        tool(
            "doctor_machine",
            "Run a read-only machine, user, Runtime, Skill, MCP, and instruction-context health check.",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            "work_dispatch",
            "Asynchronously dispatch coding or repository work to a hidden runtime worker (e.g. codex, claude, grok) in an external directory. Returns the dispatch id immediately; the worker's concise result will be delivered back into your direct chat when finished.",
            json!({
                "type": "object",
                "properties": {
                    "runtime": {"type": "string", "description": "Target runtime key, e.g. codex, claude, grok."},
                    "dir": {"type": "string", "description": "Absolute path to an existing directory (usually a repository)."},
                    "brief": {"type": "string", "description": "Self-contained task instructions for the worker."},
                    "source": {"type": "string", "description": "Optional opaque source reference (title or URL) kept alongside the dispatch."},
                    "model": {"type": "string", "description": "Optional runtime model override."},
                    "session": {"type": "string", "enum": ["auto", "fresh", "reuse"], "description": "Worker session lifecycle mode (default auto; fresh forces a clean session)."},
                    "permission_mode": {"type": "string", "enum": ["accept_edits", "read_only"], "description": "Permission ceiling for the worker (default accept_edits; bypass is rejected)."}
                },
                "required": ["runtime", "dir", "brief"]
            }),
        ),
        tool(
            "work_list",
            "List asynchronous work dispatches created by this agent.",
            json!({
                "type": "object",
                "properties": {
                    "status": {"type": "string", "enum": ["queued", "running", "done", "failed", "cancelled", "all"]},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200}
                }
            }),
        ),
        tool(
            "work_cancel",
            "Cancel a queued or running work dispatch created by this agent.",
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "Work dispatch UUID to cancel."}
                },
                "required": ["id"]
            }),
        ),
    ]
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({"name": name, "description": description, "inputSchema": input_schema})
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn render_tool_value(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn parse_http_json(response: &[u8]) -> Result<Value, BridgeError> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| BridgeError::Config("invalid HTTP response".to_owned()))?;
    let headers = String::from_utf8_lossy(&response[..header_end]);
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| BridgeError::Config("invalid HTTP status line".to_owned()))?;
    let mut body = response[header_end + 4..].to_vec();
    if headers.lines().any(|line| {
        line.to_ascii_lowercase()
            .starts_with("transfer-encoding: chunked")
    }) {
        body = decode_chunked(&body)?;
    }
    if !(200..300).contains(&status) {
        return Err(BridgeError::Http {
            status,
            body: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    if body.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&body)?)
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, BridgeError> {
    let mut cursor = 0;
    let mut decoded = Vec::new();
    loop {
        let line_end = body[cursor..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| BridgeError::Config("invalid chunked response".to_owned()))?
            + cursor;
        let size_text = String::from_utf8_lossy(&body[cursor..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or_default(), 16)
            .map_err(|_| BridgeError::Config("invalid chunk size".to_owned()))?;
        cursor = line_end + 2;
        if size == 0 {
            break;
        }
        let end = cursor.saturating_add(size);
        if end > body.len() {
            return Err(BridgeError::Config("truncated chunked response".to_owned()));
        }
        decoded.extend_from_slice(&body[cursor..end]);
        cursor = end.saturating_add(2);
    }
    Ok(decoded)
}

fn required_string(
    arguments: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<String, BridgeError> {
    optional_string(arguments, key)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| BridgeError::Config(format!("{key} is required")))
}

fn required_string_alias(
    arguments: &serde_json::Map<String, Value>,
    canonical: &str,
    aliases: &[&str],
) -> Result<String, BridgeError> {
    arguments
        .get(canonical)
        .or_else(|| aliases.iter().find_map(|alias| arguments.get(*alias)))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| BridgeError::Config(format!("{canonical} is required")))
}

fn memory_scope_query(
    arguments: &serde_json::Map<String, Value>,
    scope_key: &str,
    channel_key: &str,
) -> Result<String, BridgeError> {
    Ok(memory_scope_serializer(arguments, scope_key, channel_key)?.finish())
}

fn memory_scope_serializer(
    arguments: &serde_json::Map<String, Value>,
    scope_key: &str,
    channel_key: &str,
) -> Result<url::form_urlencoded::Serializer<'static, String>, BridgeError> {
    let scope = optional_string(arguments, scope_key).unwrap_or_else(|| "agent".to_owned());
    if !matches!(scope.as_str(), "agent" | "channel") {
        return Err(BridgeError::Config(format!(
            "{scope_key} must be agent or channel"
        )));
    }
    let channel_id = optional_string(arguments, channel_key);
    if scope == "channel" && channel_id.as_deref().unwrap_or_default().is_empty() {
        return Err(BridgeError::Config(format!(
            "{channel_key} is required for channel memory"
        )));
    }
    if scope == "agent" && channel_id.is_some() {
        return Err(BridgeError::Config(format!(
            "{channel_key} is forbidden for agent memory"
        )));
    }
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("scope", &scope);
    if let Some(channel_id) = channel_id {
        query.append_pair("channel_id", &channel_id);
    }
    Ok(query)
}

fn required_array(
    arguments: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<Value>, BridgeError> {
    arguments
        .get(key)
        .and_then(Value::as_array)
        .filter(|values| !values.is_empty())
        .cloned()
        .ok_or_else(|| BridgeError::Config(format!("{key} is required")))
}

fn required_i64(
    arguments: &serde_json::Map<String, Value>,
    canonical: &str,
    aliases: &[&str],
) -> Result<i64, BridgeError> {
    arguments
        .get(canonical)
        .or_else(|| aliases.iter().find_map(|alias| arguments.get(*alias)))
        .and_then(Value::as_i64)
        .ok_or_else(|| BridgeError::Config(format!("{canonical} is required")))
}

fn optional_string(arguments: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn optional_i64(arguments: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    arguments.get(key).and_then(Value::as_i64)
}

fn copy_optional(
    source: &serde_json::Map<String, Value>,
    target: &mut serde_json::Map<String, Value>,
    canonical: &str,
    aliases: &[&str],
) {
    if let Some(value) = source
        .get(canonical)
        .or_else(|| aliases.iter().find_map(|alias| source.get(*alias)))
    {
        target.insert(canonical.to_owned(), value.clone());
    }
}

fn append_optional_query(
    arguments: &serde_json::Map<String, Value>,
    query: &mut url::form_urlencoded::Serializer<'_, String>,
    canonical: &str,
    aliases: &[&str],
) {
    let Some(value) = arguments
        .get(canonical)
        .or_else(|| aliases.iter().find_map(|alias| arguments.get(*alias)))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return;
    };
    query.append_pair(canonical, value);
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    for (index, arg) in args.iter().enumerate() {
        if arg == name {
            return args.get(index + 1).cloned();
        }
        if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            return Some(value.to_owned());
        }
    }
    None
}

fn required_flag(args: &[String], name: &str) -> Result<String, BridgeError> {
    flag_value(args, name)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| BridgeError::Config(format!("{name} is required")))
}

fn numeric_flag(args: &[String], name: &str) -> Option<i64> {
    flag_value(args, name).and_then(|value| value.parse().ok())
}

fn required_numeric_flag(args: &[String], name: &str) -> Result<i64, BridgeError> {
    flag_value(args, name)
        .ok_or_else(|| BridgeError::Config(format!("{name} is required")))?
        .parse()
        .map_err(|_| BridgeError::Config(format!("{name} must be an integer")))
}

fn numeric_list_flag(args: &[String], name: &str) -> Result<Vec<i64>, BridgeError> {
    let Some(value) = flag_value(args, name) else {
        return Ok(Vec::new());
    };
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse()
                .map_err(|_| BridgeError::Config(format!("{name} must contain integers")))
        })
        .collect()
}

fn string_list_flag(args: &[String], name: &str) -> Vec<String> {
    flag_value(args, name)
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::thread;

    use super::*;

    #[derive(Default)]
    struct FakeBackend {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl ToolBackend for FakeBackend {
        fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, BridgeError> {
            self.calls
                .lock()
                .expect("calls")
                .push((name.to_owned(), arguments.clone()));
            Ok(json!({"ok": true}))
        }
    }

    fn serve_one_json(response: Value) -> (std::net::SocketAddr, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock API");
        let address = listener.local_addr().expect("mock API address");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept bridge request");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = stream.read(&mut buffer).expect("read bridge request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or_default();
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            let body = serde_json::to_vec(&response).expect("serialize mock response");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .expect("write mock headers");
            stream.write_all(&body).expect("write mock body");
            String::from_utf8(request).expect("UTF-8 request")
        });
        (address, server)
    }

    #[test]
    fn mcp_initialize_list_and_call_follow_json_rpc_contract() {
        let backend = FakeBackend::default();
        let initialize = handle_mcp_request(
            &backend,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
        )
        .expect("initialize response");
        assert_eq!(initialize["result"]["serverInfo"]["name"], "chat");

        let list = handle_mcp_request(
            &backend,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        )
        .expect("list response");
        assert!(list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "send_message"));
        assert!(list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "claim_tasks"));
        assert!(list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "memory_write"));
        assert!(!list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"]
                .as_str()
                .is_some_and(|name| name.contains("wiki"))));
        assert!(list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "channel_create"));
        assert!(list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "agent_create"));
        assert!(list["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|tool| tool["name"] == "doctor_machine"));

        let call = handle_mcp_request(
            &backend,
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"send_message","arguments":{"content":"hello"}}}),
        )
        .expect("call response");
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(backend.calls.lock().expect("calls")[0].0, "send_message");
    }

    #[test]
    fn action_parser_supports_friendly_message_and_working_commands() {
        let backend = FakeBackend::default();
        let send = run_action(
            &backend,
            &[
                "message".to_owned(),
                "send".to_owned(),
                "--target".to_owned(),
                "#ops".to_owned(),
                "--content".to_owned(),
                "done".to_owned(),
            ],
        );
        assert_eq!(send["ok"], true);
        let calls = backend.calls.lock().expect("calls");
        assert_eq!(calls[0].0, "send_message");
        assert_eq!(calls[0].1["target"], "#ops");
        drop(calls);

        let work = run_action(
            &backend,
            &[
                "self".to_owned(),
                "set-work".to_owned(),
                "--summary".to_owned(),
                "ship bridge".to_owned(),
            ],
        );
        assert_eq!(work["ok"], true);
        assert_eq!(
            backend.calls.lock().expect("calls")[1].0,
            "set_working_state"
        );

        let claim = run_action(
            &backend,
            &[
                "task".to_owned(),
                "claim".to_owned(),
                "--channel".to_owned(),
                "#ops".to_owned(),
                "--task-numbers".to_owned(),
                "2,3".to_owned(),
            ],
        );
        assert_eq!(claim["ok"], true);
        let calls = backend.calls.lock().expect("calls");
        assert_eq!(calls[2].0, "claim_tasks");
        assert_eq!(calls[2].1["task_numbers"], json!([2, 3]));
        drop(calls);

        let memory = run_action(
            &backend,
            &[
                "memory".to_owned(),
                "write".to_owned(),
                "--type".to_owned(),
                "project".to_owned(),
                "--topic".to_owned(),
                "apollo".to_owned(),
                "--description".to_owned(),
                "Apollo plan".to_owned(),
                "--body".to_owned(),
                "Ship it".to_owned(),
            ],
        );
        assert_eq!(memory["ok"], true);
        let calls = backend.calls.lock().expect("calls");
        assert_eq!(calls[3].0, "memory_write");
        assert_eq!(calls[3].1["scope"], "agent");
    }

    #[test]
    fn action_parser_supports_agent_and_channel_self_organization() {
        let backend = FakeBackend::default();

        let channel = run_action(
            &backend,
            &[
                "channel".to_owned(),
                "create".to_owned(),
                "--name".to_owned(),
                "research".to_owned(),
                "--description".to_owned(),
                "Long-running research coordination".to_owned(),
                "--idempotency-key".to_owned(),
                "idem-channel-1".to_owned(),
                "--source-session-id".to_owned(),
                "session-1".to_owned(),
            ],
        );
        assert_eq!(channel["ok"], true);

        let agent = run_action(
            &backend,
            &[
                "agent".to_owned(),
                "create".to_owned(),
                "--name".to_owned(),
                "reviewer".to_owned(),
                "--instructions".to_owned(),
                "Review research notes".to_owned(),
                "--channel".to_owned(),
                "#research".to_owned(),
                "--role".to_owned(),
                "reviewer".to_owned(),
                "--idempotency-key".to_owned(),
                "idem-agent-1".to_owned(),
            ],
        );
        assert_eq!(agent["ok"], true);

        let join = run_action(
            &backend,
            &[
                "channel".to_owned(),
                "join-agent".to_owned(),
                "--channel".to_owned(),
                "#research".to_owned(),
                "--agent-id".to_owned(),
                "agent-reviewer".to_owned(),
                "--role".to_owned(),
                "reviewer".to_owned(),
            ],
        );
        assert_eq!(join["ok"], true);

        let calls = backend.calls.lock().expect("calls");
        assert_eq!(calls[0].0, "channel_create");
        assert_eq!(calls[0].1["name"], "research");
        assert_eq!(calls[0].1["idempotency_key"], "idem-channel-1");
        assert_eq!(calls[0].1["source_session_id"], "session-1");
        assert_eq!(calls[1].0, "agent_create");
        assert_eq!(calls[1].1["channel"], "#research");
        assert_eq!(calls[1].1["role"], "reviewer");
        assert_eq!(calls[2].0, "channel_join_agent");
        assert_eq!(calls[2].1["agent_id"], "agent-reviewer");
    }

    #[test]
    fn memory_http_routes_follow_bridge_contract() {
        let (address, server) = serve_one_json(json!({"version": 1}));
        let backend = HttpToolBackend::new(BridgeConfig {
            agent_id: "agent-knowledge".to_owned(),
            server_url: format!("http://{address}"),
            auth_token: "test-token".to_owned(),
        })
        .expect("bridge backend");
        backend
            .call_tool(
                "memory_write",
                &json!({
                    "scope": "channel",
                    "channel_id": "channel-1",
                    "type": "project",
                    "topic": "apollo",
                    "description": "Apollo plan",
                    "body": "Ship it"
                }),
            )
            .expect("memory write");
        let request = server.join().expect("mock server");
        assert!(request
            .starts_with("POST /api/bridge/agents/agent-knowledge/memory/topic HTTP/1.1\r\n"));
        assert!(request.ends_with(
            r##"{"body":"Ship it","channel_id":"channel-1","description":"Apollo plan","scope":"channel","topic":"apollo","type":"project"}"##
        ));
    }

    #[test]
    fn self_organization_http_routes_follow_bridge_contract() {
        let (address, server) = serve_one_json(json!({"id": "channel-1"}));
        let backend = HttpToolBackend::new(BridgeConfig {
            agent_id: "agent-founder".to_owned(),
            server_url: format!("http://{address}"),
            auth_token: "test-token".to_owned(),
        })
        .expect("bridge backend");
        backend
            .call_tool(
                "channel_create",
                &json!({
                    "name": "research",
                    "description": "Long-running research coordination",
                    "idempotency_key": "idem-channel-1",
                    "source_session_id": "session-1"
                }),
            )
            .expect("channel create");
        let request = server.join().expect("mock server");
        assert!(request.starts_with("POST /api/bridge/agents/agent-founder/channels HTTP/1.1\r\n"));
        assert!(request.contains("Authorization: Bearer test-token\r\n"));
        assert!(request.ends_with(
            r##"{"description":"Long-running research coordination","idempotency_key":"idem-channel-1","name":"research","source_session_id":"session-1"}"##
        ));

        let (address, server) = serve_one_json(json!({"joined": true}));
        let backend = HttpToolBackend::new(BridgeConfig {
            agent_id: "agent-founder".to_owned(),
            server_url: format!("http://{address}"),
            auth_token: "test-token".to_owned(),
        })
        .expect("bridge backend");
        backend
            .call_tool(
                "channel_join_agent",
                &json!({
                    "channel": "#research",
                    "agent_id": "agent-reviewer",
                    "role": "reviewer"
                }),
            )
            .expect("channel join agent");
        let request = server.join().expect("mock server");
        assert!(request
            .starts_with("POST /api/bridge/agents/agent-founder/channels/join-agent HTTP/1.1\r\n"));
        assert!(request.ends_with(
            r##"{"agent_id":"agent-reviewer","channel":"#research","role":"reviewer"}"##
        ));
    }

    #[test]
    fn parses_content_length_and_chunked_http_json() {
        assert_eq!(
            parse_http_json(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}")
                .expect("content length"),
            json!({"ok": true})
        );
        assert_eq!(
            parse_http_json(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nb\r\n{\"ok\":true}\r\n0\r\n\r\n"
            )
            .expect("chunked"),
            json!({"ok": true})
        );
    }

    #[test]
    fn http_backend_sends_authenticated_json_to_agent_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock API");
        let address = listener.local_addr().expect("mock API address");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept bridge request");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("set read timeout");
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = stream.read(&mut buffer).expect("read bridge request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or_default();
                if request.len() >= header_end + 4 + content_length {
                    break;
                }
            }
            stream
                .write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: 18\r\nConnection: close\r\n\r\n{\"delivered\":true}",
                )
                .expect("write mock response");
            String::from_utf8(request).expect("UTF-8 request")
        });

        let backend = HttpToolBackend::new(BridgeConfig {
            agent_id: "agent-123".to_owned(),
            server_url: format!("http://{address}"),
            auth_token: "scoped-token".to_owned(),
        })
        .expect("bridge backend");
        let response = backend
            .call_tool(
                "send_message",
                &json!({"target": "#ops", "content": "done"}),
            )
            .expect("send message");

        assert_eq!(response, json!({"delivered": true}));
        let request = server.join().expect("mock API thread");
        assert!(request.starts_with("POST /api/bridge/agents/agent-123/messages HTTP/1.1\r\n"));
        assert!(request.contains("Authorization: Bearer scoped-token\r\n"));
        assert!(request.ends_with(r##"{"content":"done","target":"#ops"}"##));
    }

    #[test]
    fn http_backend_rejects_remote_hosts_and_missing_tokens() {
        let remote = HttpToolBackend::new(BridgeConfig {
            agent_id: "agent-123".to_owned(),
            server_url: "http://example.com:8090".to_owned(),
            auth_token: "scoped-token".to_owned(),
        })
        .expect_err("remote bridge target must be rejected");
        assert!(remote.to_string().contains("loopback"));

        let missing_token = HttpToolBackend::new(BridgeConfig {
            agent_id: "agent-123".to_owned(),
            server_url: "http://127.0.0.1:8090".to_owned(),
            auth_token: String::new(),
        })
        .expect_err("empty bridge token must be rejected");
        assert!(missing_token.to_string().contains("token"));
    }

    #[test]
    fn http_authority_brackets_ipv6_loopback_hosts() {
        let ipv6 = Url::parse("http://[::1]:8090").expect("IPv6 loopback URL");
        assert_eq!(
            http_authority(&ipv6, 8090).expect("IPv6 authority"),
            "[::1]:8090"
        );

        let ipv4 = Url::parse("http://127.0.0.1:8090").expect("IPv4 loopback URL");
        assert_eq!(
            http_authority(&ipv4, 8090).expect("IPv4 authority"),
            "127.0.0.1:8090"
        );
    }

    #[test]
    fn work_actions_parse_and_route_to_work_endpoints() {
        let backend = FakeBackend::default();
        let dispatch_out = run_action(
            &backend,
            &[
                "work".to_owned(),
                "dispatch".to_owned(),
                "--runtime".to_owned(),
                "codex".to_owned(),
                "--dir".to_owned(),
                "/tmp/repo".to_owned(),
                "--brief".to_owned(),
                "fix tests".to_owned(),
                "--source".to_owned(),
                "https://example.com/item/1".to_owned(),
            ],
        );
        assert_eq!(dispatch_out["ok"], true);
        assert_eq!(dispatch_out["action"], "work.dispatch");

        let list_out = run_action(
            &backend,
            &[
                "work".to_owned(),
                "list".to_owned(),
                "--status".to_owned(),
                "running".to_owned(),
            ],
        );
        assert_eq!(list_out["ok"], true);
        assert_eq!(list_out["action"], "work.list");

        let cancel_out = run_action(
            &backend,
            &[
                "work".to_owned(),
                "cancel".to_owned(),
                "--id".to_owned(),
                "disp-1".to_owned(),
            ],
        );
        assert_eq!(cancel_out["ok"], true);
        assert_eq!(cancel_out["action"], "work.cancel");

        let calls = backend.calls.lock().expect("calls");
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].0, "work_dispatch");
        assert_eq!(calls[0].1["runtime"], "codex");
        assert_eq!(calls[0].1["dir"], "/tmp/repo");
        assert_eq!(calls[0].1["brief"], "fix tests");
        assert_eq!(calls[0].1["source"], "https://example.com/item/1");
        assert_eq!(calls[1].0, "work_list");
        assert_eq!(calls[1].1["status"], "running");
        assert_eq!(calls[2].0, "work_cancel");
        assert_eq!(calls[2].1["id"], "disp-1");

        let (address, server) = serve_one_json(json!({"id": "d-1", "status": "queued"}));
        let http = HttpToolBackend::new(BridgeConfig {
            agent_id: "assistant-1".to_owned(),
            server_url: format!("http://{address}"),
            auth_token: "tok".to_owned(),
        })
        .expect("http backend");
        let resp = http
            .call_tool(
                "work_dispatch",
                &json!({"runtime": "codex", "dir": "/tmp/repo", "brief": "hello"}),
            )
            .expect("work_dispatch call");
        assert_eq!(resp["status"], "queued");
        let raw_req = server.join().expect("server thread");
        assert!(raw_req.starts_with("POST /api/bridge/agents/assistant-1/work/dispatch HTTP/1.1\r\n"));
    }

    #[test]
    fn self_status_and_fork_actions_route_correctly() {
        let backend = FakeBackend::default();
        let status_out = run_action(&backend, &["self".to_owned(), "status".to_owned()]);
        assert_eq!(status_out["ok"], true);
        assert_eq!(status_out["action"], "self.status");

        let fork_out = run_action(
            &backend,
            &[
                "self".to_owned(),
                "fork".to_owned(),
                "--reason".to_owned(),
                "context_reset: rotate".to_owned(),
            ],
        );
        assert_eq!(fork_out["ok"], true);
        assert_eq!(fork_out["action"], "self.fork");

        let calls = backend.calls.lock().expect("calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "self_status");
        assert_eq!(calls[1].0, "fork_thread");
        assert_eq!(calls[1].1["reason"], "context_reset: rotate");
    }
}
