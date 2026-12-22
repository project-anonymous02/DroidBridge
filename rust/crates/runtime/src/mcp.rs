//! The loopback MCP 2026-07-28 facade semantics (S-MCP-001..007), independent of the HTTP library
//! that frames them; initialization-based clients of the 2025 revisions are served alongside. The facade owns no Task, Automation, capability or host truth: every tool call
//! and resource query goes to the currently authoritative Runtime through [`McpHost`].

use crate::{PortFuture, command::new_uuid};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use contract::{ErrorCode, PublicPayload, RequestId};
use domain::DomainError;
use serde_json::{Map, Value, json};
use std::{borrow::Cow, collections::BTreeSet, io::Read};

pub const MCP_PROTOCOL_VERSION: &str = "2026-07-28";
/// The initialization-based revisions the same endpoint also serves, newest first (a dual-era
/// server). A request is in that era when it carries one of these in `MCP-Protocol-Version` or no
/// such header at all, which those revisions read as 2025-03-26.
pub const MCP_LEGACY_PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];
pub const MCP_BODY_LIMIT_BYTES: usize = 262_144;
pub const MCP_RESPONSE_LIMIT_BYTES: usize = 12_000_000;
pub const MCP_STABLE_PORT: u16 = 8765;
pub const MCP_DEBUG_PORT: u16 = 18765;
/// The root edition listens on its own ports, so both editions can serve on one phone.
pub const MCP_ROOT_STABLE_PORT: u16 = 8766;
pub const MCP_ROOT_DEBUG_PORT: u16 = 18766;
/// The R-TOOL-001 mother tools in their fixed `tools/list` order.
pub const MCP_TOOL_NAMES: [&str; 9] = [
    "context",
    "filesystem",
    "command",
    "network",
    "visual",
    "read",
    "android",
    "automation",
    "task_control",
];
const REF_FIELDS: [&str; 4] = ["stdout_ref", "stderr_ref", "data_ref", "image_ref"];

/// What each mother tool tells an AI client before it is called: display title, usage points and
/// the MCP behavior hints. A tool with any mutating action is not read-only; hints are advisory.
struct ToolPresentation {
    title: &'static str,
    description: &'static str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    open_world: bool,
}

const fn presentation(name: &str) -> ToolPresentation {
    let (title, description, read_only, destructive, idempotent, open_world) = match name.as_bytes()
    {
        b"context" => (
            "Device context",
            concat!(
                "- Check device, Runtime readiness and capabilities with status. A task need not start with it: call the tool you need, and check status when a call fails.\n",
                "- status.product names the installed version, the newest signed release once checked, and DroidBridge's source and issue URLs.\n",
                "- Use detail=\"full\" for versions, grants and compatibility.\n",
                "- catalog with namespace=<tool> lists that tool's actions and every field their input takes. Read it before an action whose fields you cannot see.\n",
                "- diagnostics returns the fault records the App's diagnostics export holds."
            ),
            true,
            false,
            true,
            false,
        ),
        b"filesystem" => (
            "Files",
            concat!(
                "- Inspect, read, write, manage, archive and download files.\n",
                "- Paged reads: encoding=\"base64\"; advance by returned_bytes until truncated=false.\n",
                "- Async operations return task_id."
            ),
            false,
            true,
            false,
            true,
        ),
        b"command" => (
            "Shell commands",
            concat!(
                "- Run commands with an explicit, supported run_as.\n",
                "- Use as_task=true for long-running commands.\n",
                "- To install an APK, first put it under /data/local/tmp: Android's installer cannot read /sdcard.\n",
                "- Success: state=\"completed\" and exit_code=0, including the nested command result."
            ),
            false,
            true,
            false,
            true,
        ),
        b"network" => (
            "Network",
            concat!(
                "- Inspect networks, diagnose connections, capture or inject packets.\n",
                "- Capture: select an interface, filter and limits; retain capture_id and task_id.\n",
                "- Stop the capture, confirm Task completion, then read the retained capture."
            ),
            false,
            true,
            false,
            true,
        ),
        b"visual" => (
            "Screen",
            concat!(
                "- Observe, view images or interact. observe returns UI controls by default; request include_image=true only when visual appearance or image-only content is needed. The separate read tool returns actual rendered screen pixels as native MCP image content, without OCR or UI-node dependence.\n",
                "- To read text or find a labelled control, observe with include_image=false. For what only a picture shows, include_nodes=false.\n",
                "- Coordinates: current observation_id and native display pixels. One observation_id serves any number of coordinate inputs for 5 minutes, as long as the same app is in front and the same control is at that spot.\n",
                "- When the user shares their screen with you live, you already see it: observe once with screen=\"main\", include_image=false and include_nodes=false, then send inputs with that observation_id. Take a screenshot only when the live picture is not clear enough.\n",
                "- Text without node_ref and keys other than Wake Up need the observation_id they follow.\n",
                "- Text: focus the editor first. Verify the UI after interactions: with observe=true an interaction returns the new screen itself, so call observe only for a screenshot.\n",
                "- When you know the next few inputs, send them together with action sequence instead of one call each. A step can name a control by its label, even one that only appears after an earlier step.\n",
                "- To check only which app is in front, observe with include_image=false and include_nodes=false and read `foreground`.\n",
                "- You work on a second screen while the user keeps using the phone: open the app with android launch, which returns its screen, then interact. ",
                "To see what the user has on their own screen, observe with screen=\"main\"; leave it alone otherwise. `screen` in each result says which one it shows.\n",
                "- When the user has to do something midway, call second_screen hand_over with then=resume and a message; `handoff` says when they are done.\n",
                "- When you are finished: second_screen close, or hand_over with then=keep to leave the app open for the user."
            ),
            false,
            true,
            false,
            false,
        ),
        b"android" => (
            "Android apps",
            concat!(
                "- Inspect packages, launch apps/intents, access clipboard and notifications.\n",
                "- launch package opens the app, by the name the phone shows or its package name, on the second screen and returns its screen, for you to work in with visual; screen=\"main\" puts it in front of the user. Component launches and intents always open in front of the user.\n",
                "- What opens in front of the user reports `foreground`: only `confirmed` means it is on screen. `phone_locked`: ask the user to unlock. Otherwise observe before continuing."
            ),
            false,
            true,
            false,
            false,
        ),
        b"automation" => (
            "Automations",
            concat!(
                "- List, inspect, save, enable, delete and run automations.\n",
                "- Read current records; supply expected_revision where required.\n",
                "- element resolves targets by text at run time. run returns task_id."
            ),
            false,
            true,
            false,
            false,
        ),
        _ => (
            "Tasks",
            concat!(
                "- List, inspect or cancel Tasks by task_id.\n",
                "- Poll get until completed, failed, cancelled or interrupted; inspect result/error.\n",
                "- cancel_requested=true alone does not confirm cancellation; check the terminal state."
            ),
            false,
            true,
            false,
            false,
        ),
    };
    ToolPresentation {
        title,
        description,
        read_only,
        destructive,
        idempotent,
        open_world,
    }
}
fn tool_examples(name: &str) -> Result<Value, DomainError> {
    Ok(match name {
        "context" => json!([
            {
                "action": "status",
                "input": {}
            },
            {
                "action": "status",
                "input": {
                    "detail": "full"
                }
            },
            {
                "action": "diagnostics",
                "input": {}
            }
        ]),
        "filesystem" => json!([
            {
                "action": "read",
                "input": {
                    "target": {
                        "type": "path",
                        "value": "/sdcard/Download/example.txt"
                    },
                    "encoding": "base64",
                    "offset": 0,
                    "max_bytes": 1024
                }
            }
        ]),
        "command" => json!([
            {
                "action": "run",
                "input": {
                    "command": "id",
                    "run_as": "shell"
                }
            },
            {
                "action": "run",
                "input": {
                    "command": "id",
                    "run_as": "shell",
                    "as_task": true
                }
            }
        ]),
        "network" => json!([
            {
                "action": "inspect",
                "input": {
                    "scope": "interfaces",
                    "max_entries": 20
                }
            }
        ]),
        "visual" => json!([
            {
                "action": "observe",
                "input": {
                    "include_image": true,
                    "include_nodes": false
                }
            },
            {
                "action": "observe",
                "input": {
                    "screen": "main"
                }
            },
            {
                "action": "interact",
                "input": {
                    "operation": "tap",
                    "target": "coordinate",
                    "observation_id": "11111111-1111-4111-8111-111111111111",
                    "x": 320,
                    "y": 900
                }
            },
            {
                "action": "interact",
                "input": {
                    "operation": "text",
                    "text": "Test message",
                    "observation_id": "11111111-1111-4111-8111-111111111111"
                }
            },
            {
                "action": "interact",
                "input": {
                    "operation": "key",
                    "key_code": 4,
                    "observation_id": "11111111-1111-4111-8111-111111111111"
                }
            }
        ]),
        "android" => json!([
            {
                "action": "package",
                "input": {
                    "operation": "list",
                    "include_system": false,
                    "limit": 10
                }
            },
            {
                "action": "launch",
                "input": {
                    "operation": "package",
                    "package_name": "com.android.settings"
                }
            },
            {
                "action": "clipboard",
                "input": {
                    "operation": "read"
                }
            }
        ]),
        "automation" => json!([
            {
                "action": "list",
                "input": {
                    "limit": 10
                }
            }
        ]),
        "task_control" => json!([
            {
                "action": "get",
                "input": {
                    "task_id": "11111111-1111-4111-8111-111111111111"
                }
            },
            {
                "action": "list",
                "input": {
                    "states": [
                        "running"
                    ],
                    "limit": 20
                }
            }
        ]),
        _ => return Err(generated_contract_invalid()),
    })
}

const REF_EXPIRY_BATCH: usize = 32;
const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const META_REQUEST_ID: &str = "io.droidbridge/requestId";
const META_REF_EXPIRIES: &str = "io.droidbridge/refExpiries";
const META_CALL_STAGE: &str = "io.droidbridge/stage";

/// Errors the phone may raise after the effect already happened, such as a start that timed out
/// once Android had begun it; the caller must observe before repeating the call.
const EFFECT_UNKNOWN_CODES: &[&str] = &[
    "TIMEOUT",
    "IO_ERROR",
    "EXECUTION_FAILED",
    "INTERNAL_ERROR",
    "CANCEL_FAILED",
];

/// How far a `tools/call` got, as its reply reports it.
#[derive(Clone, Copy)]
enum CallStage {
    /// The facade refused it before handing it to the Runtime; nothing ran.
    NotSent,
    /// The Runtime answered it with an error; the error says what was refused.
    Failed,
    /// The Runtime served it; any error is about returning the result.
    Completed,
    /// It may have run: the hand-over or the answer failed. The same request id names it on retry.
    Unknown,
}

/// The line a model reads beside every `tools/call` result: which request this was and how far it
/// got. `_meta` carries the same facts for clients that read it.
fn stage_note(request_id: &RequestId, stage: CallStage) -> Value {
    let text = match stage {
        CallStage::NotSent => "not sent: DroidBridge refused it before the phone ran anything",
        CallStage::Failed => "failed on the phone: the error above says what was refused",
        CallStage::Completed => "completed on the phone",
        CallStage::Unknown => {
            "outcome unknown: it may have run; observe the phone before repeating it"
        }
    };
    json!({
        "type": "text",
        "text": format!("DroidBridge request {}: {text}", json!(request_id).as_str().unwrap_or_default()),
    })
}

impl CallStage {
    const fn as_wire(self) -> &'static str {
        match self {
            Self::NotSent => "not_sent",
            Self::Failed => "failed",
            Self::Completed => "completed",
            Self::Unknown => "unknown",
        }
    }
}

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// One HTTP request as framed by the loopback listener.
#[derive(Clone, Debug, Default)]
pub struct McpRequest {
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Who a transport admitted: its connection, and the name the user approved it under.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpCaller {
    pub id: Cow<'static, str>,
    pub agent: Option<Cow<'static, str>>,
}

impl McpCaller {
    /// Whoever holds the token of the local endpoint.
    const LOCAL: Self = Self {
        id: Cow::Borrowed("local"),
        agent: None,
    };
    pub(crate) const CHATGPT_TUNNEL: Self = Self {
        id: Cow::Borrowed("chatgpt_tunnel"),
        agent: Some(Cow::Borrowed("ChatGPT")),
    };
}

/// One HTTP response; a present body is always `application/json`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpResponse {
    pub status: u16,
    pub body: Option<Vec<u8>>,
}

/// The authoritative host's answer to one S-MCP-006 internal artifact query.
#[derive(Debug)]
pub struct McpArtifactReply {
    pub payload: Value,
    /// Exactly one read-only descriptor for an artifact read, and none otherwise.
    pub descriptor: Option<std::fs::File>,
}

/// A live screen read. Its descriptor is transient and is never published to ArtifactPort.
#[derive(Debug)]
pub struct McpScreenReadReply {
    pub payload: Value,
    pub descriptor: std::fs::File,
}

/// At most this many resources are listed per `resources/list` page (S-MCP-006).
pub const MCP_RESOURCE_PAGE_SIZE: usize = 200;

/// One S-MCP-006 internal artifact query as the authoritative host decodes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum McpArtifactQuery {
    List { cursor: Option<String> },
    Read { uri: String },
    Metadata { refs: Vec<String> },
}

impl McpArtifactQuery {
    /// Whether a RuntimeForward payload is an internal artifact query rather than a public
    /// Contract request; the two envelopes share no top-level key besides `protocol_version`.
    pub fn is_artifact_query(payload: &Value) -> bool {
        payload.get("artifact_query").is_some()
    }

    pub fn decode(payload: &Value) -> Result<Self, DomainError> {
        let invalid = || DomainError::new(ErrorCode::InvalidArgument, "artifact query is invalid");
        let envelope = payload
            .as_object()
            .filter(|envelope| {
                envelope.len() == 2 && envelope.get("protocol_version") == Some(&json!(1))
            })
            .ok_or_else(invalid)?;
        let query = envelope
            .get("artifact_query")
            .and_then(Value::as_object)
            .ok_or_else(invalid)?;
        match query.get("operation").and_then(Value::as_str) {
            Some("list") if only_keys(query, &["operation", "cursor"]) => {
                match query.get("cursor") {
                    None => Ok(Self::List { cursor: None }),
                    Some(Value::String(cursor)) => Ok(Self::List {
                        cursor: Some(cursor.clone()),
                    }),
                    Some(_) => Err(invalid()),
                }
            }
            Some("read") if query.len() == 2 => query
                .get("uri")
                .and_then(Value::as_str)
                .map(|uri| Self::Read {
                    uri: uri.to_owned(),
                })
                .ok_or_else(invalid),
            Some("metadata") if query.len() == 2 => {
                let refs = query
                    .get("refs")
                    .and_then(Value::as_array)
                    .ok_or_else(invalid)?
                    .iter()
                    .map(|artifact_ref| artifact_ref.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(invalid)?;
                let unique = refs.iter().collect::<BTreeSet<_>>();
                if refs.is_empty() || refs.len() > REF_EXPIRY_BATCH || unique.len() != refs.len() {
                    return Err(invalid());
                }
                Ok(Self::Metadata { refs })
            }
            _ => Err(invalid()),
        }
    }
}

/// The single host path shared by `tools/call` and resource queries: the APK Runtime while it is
/// authoritative, otherwise the live Magisk Core through RuntimeForward.
pub trait McpHost: Send + Sync {
    /// Submits one canonical S-CONTRACT-003 envelope and returns the canonical response bytes.
    fn submit<'a>(&'a self, envelope: Vec<u8>) -> PortFuture<'a, Result<Vec<u8>, DomainError>>;

    /// Answers one S-MCP-006 internal artifact query from the authoritative ArtifactStore.
    fn artifact_query<'a>(
        &'a self,
        query: Value,
    ) -> PortFuture<'a, Result<McpArtifactReply, DomainError>>;

    /// Captures one live screen frame without publishing it to persistent artifact storage.
    fn read_screen<'a>(&'a self, _screen: String) -> PortFuture<'a, Result<McpScreenReadReply, DomainError>> {
        Box::pin(async {
            Err(DomainError::new(ErrorCode::CapabilityUnavailable, "live screen read is unavailable on this host"))
        })
    }
}

pub struct McpFacade<H> {
    host: H,
    product_version: String,
    tools: Value,
}

impl<H: McpHost> McpFacade<H> {
    /// Builds the facade for one build endpoint. Tool schemas are projected once from the
    /// generated Contract artifacts, never authored separately (S-CONTRACT-001).
    pub fn new(host: H, product_version: String) -> Result<Self, DomainError> {
        if product_version.is_empty() {
            return Err(DomainError::new(
                ErrorCode::InvalidArgument,
                "MCP product version is empty",
            ));
        }
        Ok(Self {
            host,
            product_version,
            tools: tool_definitions()?,
        })
    }

    /// Handles one HTTP request against the token currently committed by the settings owner.
    pub async fn handle(&self, request: McpRequest, accepted_token: &str) -> McpResponse {
        if request.method != "POST" {
            return McpResponse {
                status: 405,
                body: None,
            };
        }
        if !host_is_loopback(&request) || !origin_is_loopback(&request) {
            return McpResponse {
                status: 403,
                body: None,
            };
        }
        if !bearer_matches(&request, accepted_token) {
            return McpResponse {
                status: 401,
                body: None,
            };
        }
        self.handle_protocol(request, &McpCaller::LOCAL).await
    }

    /// Handles a request whose transport has already admitted it as coming from `caller`.
    pub async fn handle_tunnel(&self, request: McpRequest, caller: &McpCaller) -> McpResponse {
        if request.method != "POST" {
            return McpResponse {
                status: 405,
                body: None,
            };
        }
        self.handle_protocol(request, caller).await
    }

    async fn handle_protocol(&self, request: McpRequest, caller: &McpCaller) -> McpResponse {
        if !content_type_is_json(&request) {
            return McpResponse {
                status: 415,
                body: None,
            };
        }
        if !accept_is_acceptable(&request) {
            return McpResponse {
                status: 406,
                body: None,
            };
        }
        if request.body.len() > MCP_BODY_LIMIT_BYTES {
            return McpResponse {
                status: 413,
                body: None,
            };
        }
        let message: Value = match serde_json::from_slice(&request.body) {
            Ok(value) => value,
            Err(_) => return rpc_error(400, Value::Null, PARSE_ERROR, "Parse error", None),
        };
        let Some(object) = message.as_object() else {
            // Batches are not part of this revision.
            return rpc_error(400, Value::Null, INVALID_REQUEST, "Invalid Request", None);
        };
        if object.contains_key("result") || object.contains_key("error") {
            return rpc_error(400, Value::Null, INVALID_REQUEST, "Invalid Request", None);
        }
        let legacy = is_legacy_request(&request);
        if object.get("method").is_some_and(Value::is_string) && !object.contains_key("id") {
            // An initialization-based client sends `notifications/initialized` and may cancel, and
            // nothing is owed in reply; the stateless revision defines no client notification.
            return McpResponse {
                status: if legacy { 202 } else { 400 },
                body: None,
            };
        }
        let id = match object.get("id") {
            Some(Value::String(_)) => object["id"].clone(),
            Some(Value::Number(number)) if number.is_i64() || number.is_u64() => {
                object["id"].clone()
            }
            _ => return rpc_error(200, Value::Null, INVALID_REQUEST, "Invalid Request", None),
        };
        let (Some(Value::String(version)), Some(Value::String(method))) =
            (object.get("jsonrpc"), object.get("method"))
        else {
            return rpc_error(200, id, INVALID_REQUEST, "Invalid Request", None);
        };
        if version != "2.0" {
            return rpc_error(200, id, INVALID_REQUEST, "Invalid Request", None);
        }
        let params = match object.get("params") {
            Some(Value::Object(params)) => params.clone(),
            None => Map::new(),
            Some(_) => return rpc_error(200, id, INVALID_REQUEST, "Invalid Request", None),
        };
        if legacy {
            return self.handle_legacy(id, method, &params, caller).await;
        }
        if let Err(response) = validate_metadata_headers(&request, &id, method, &params) {
            return response;
        }
        match method.as_str() {
            "server/discover" => self.discover(id, &params),
            "tools/list" => self.list_tools(id, &params),
            "tools/call" => self.call_tool(id, &params, false, caller).await,
            "resources/list" => self.list_resources(id, &params).await,
            "resources/read" => self.read_resource(id, &params, false).await,
            _ => rpc_error(404, id, METHOD_NOT_FOUND, "Method not found", None),
        }
    }

    /// Serves an initialization-based client through the same tools and resources. No session is
    /// minted, so every request stands alone; results drop the stateless revision's own fields, and
    /// tools carry no `outputSchema`, which those revisions require to be an object schema.
    async fn handle_legacy(
        &self,
        id: Value,
        method: &str,
        params: &Map<String, Value>,
        caller: &McpCaller,
    ) -> McpResponse {
        let response = match method {
            "initialize" => return self.initialize(id, params),
            "ping" => return rpc_result(id, json!({})),
            "tools/list" => self.list_tools(id, params),
            "tools/call" => self.call_tool(id, params, true, caller).await,
            "resources/list" => self.list_resources(id, params).await,
            "resources/read" => self.read_resource(id, params, true).await,
            _ => return rpc_error(200, id, METHOD_NOT_FOUND, "Method not found", None),
        };
        legacy_projection(response, method == "tools/list")
    }

    fn initialize(&self, id: Value, params: &Map<String, Value>) -> McpResponse {
        let (Some(Value::String(requested)), Some(Value::Object(_)), Some(Value::Object(_))) = (
            params.get("protocolVersion"),
            params.get("capabilities"),
            params.get("clientInfo"),
        ) else {
            return invalid_params(
                id,
                field_detail(
                    "params",
                    "expected protocolVersion, capabilities and clientInfo",
                ),
            );
        };
        // A served revision is echoed; any other is answered with the newest one, which the client
        // then accepts or disconnects from.
        let version = MCP_LEGACY_PROTOCOL_VERSIONS
            .into_iter()
            .find(|version| version == requested)
            .unwrap_or(MCP_LEGACY_PROTOCOL_VERSIONS[0]);
        rpc_result(
            id,
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}, "resources": {}},
                "serverInfo": {"name": "DroidBridge", "version": self.product_version},
            }),
        )
    }

    fn server_meta(&self) -> Value {
        json!({META_SERVER_INFO: {"name": "DroidBridge", "version": self.product_version}})
    }

    fn discover(&self, id: Value, params: &Map<String, Value>) -> McpResponse {
        if !only_keys(params, &["_meta"]) {
            return invalid_params(id, field_detail("params", "expected only _meta"));
        }
        rpc_result(
            id,
            json!({
                "resultType": "complete",
                "supportedVersions": [MCP_PROTOCOL_VERSION],
                "capabilities": {"tools": {}, "resources": {}},
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": self.server_meta(),
            }),
        )
    }

    fn list_tools(&self, id: Value, params: &Map<String, Value>) -> McpResponse {
        if !only_keys(params, &["_meta", "cursor"]) {
            return invalid_params(id, field_detail("params", "expected only _meta and cursor"));
        }
        match params.get("cursor") {
            None => {}
            Some(Value::String(cursor)) if cursor.is_empty() => {}
            // tools/list always fits one page, so no cursor was ever issued.
            Some(_) => {
                return invalid_params(id, field_detail("params.cursor", "no such page"));
            }
        }
        rpc_result(
            id,
            json!({
                "resultType": "complete",
                "tools": self.tools,
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": self.server_meta(),
            }),
        )
    }

    /// Names the first argument that does not fit the tool's advertised schema and what it takes.
    /// When each of them fits by itself, `reason` is what the decoder found missing between them.
    fn refused_arguments(
        &self,
        name: &str,
        arguments: &Map<String, Value>,
        reason: String,
    ) -> (String, String) ¢Îi∫€k∫wµÁ_∫Yh∫⁄n∂∆Øy€h˛iÌ˝¯•zœ‹¢jh≤*?¢Îi∫ﬂ€j»lñ*lµ⁄.∂‹mFÈ‹jﬂÊûﬂﬂäW¨˝ &¶ã"£˙.∂õ≠˝∂¨Ü…b¶À]¢Îm∆€hæ'∞∂ü∫Yh∫⁄n∂äÓ±Ë^iŸı”OÊûﬂﬂäW¨˝ &¶ã"£˙.∂õ≠˝∂¨Ü…b¶À]¢Îm∆ﬂÌj)g◊M?ö{~)^≥˜(öö,äèË∫⁄n∑ˆ⁄≤%äõ-vã≠∑m¢¯û¬ñ´∂ ä