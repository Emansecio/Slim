//! Devin (Cognition) provider over the Codeium/Windsurf "Cascade" API.
//!
//! The wire is the Connect protocol on top of protobuf: unary `application/proto`
//! calls (`GetUserJwt`, `AssignModel`, `GetCliModelConfigs`) plus a server stream
//! of Connect envelopes (`application/connect+proto`, 1 flag byte + u32be length)
//! for `GetChatMessage`. This mirrors the oh-my-pi Devin provider exactly — same
//! client identity tuple (`ide_type: "chisel"` unlocks the CLI model surface and
//! the `AssignModel` router), same field layout, same auth-in-protobuf-metadata.
//! Auth never travels in headers: `Metadata.api_key` carries the credential.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::catalog_fetch::MAX_CATALOG_BYTES;
use super::{
    normalize_messages, redact_values, ConnectFrameParser, HttpRequest, PreparedProviderRequest,
    ProviderAdapter, ProviderCapabilities, ProviderError, ProviderEvent, ProviderKind,
    ProviderMessage, StreamWire, UsageBreakdown,
};

/// Base host for Devin's Cascade API (Connect protocol over HTTP/1.1).
pub const DEVIN_DEFAULT_BASE_URL: &str = "https://server.codeium.com";
/// Boot-time default; `GetCliModelConfigs` discovery replaces it with the
/// account's `default_override_model_config` once a catalog lands.
pub const DEVIN_DEFAULT_MODEL: &str = "swe-1-6";
pub const DEVIN_CHAT_MESSAGE_PATH: &str = "/exa.api_server_pb.ApiServerService/GetChatMessage";
const DEVIN_AUTH_PATH: &str = "/exa.auth_pb.AuthService/GetUserJwt";
const DEVIN_ASSIGN_MODEL_PATH: &str = "/exa.api_server_pb.ApiServerService/AssignModel";
const DEVIN_MODEL_CONFIGS_PATH: &str = "/exa.api_server_pb.ApiServerService/GetCliModelConfigs";

/// Requested `Metadata.supported_model_displays` values: MODEL_ROUTER,
/// QUICK_REVIEW plus slots 6-8 the vendored proto predates (INTERNAL_DEFAULT,
/// UNCLASSIFIED, NORMAL) — same set the omp discovery request sends.
const DEVIN_SUPPORTED_MODEL_DISPLAYS: [u64; 5] = [3, 4, 6, 7, 8];
/// Display slots the server reserves for internal/config-only entries
/// (QUICK_REVIEW, INTERNAL_DEFAULT) — filtered out of the surfaced catalog.
fn is_internal_display(option: u64) -> bool {
    matches!(option, 4 | 6)
}
/// `DisplayOption.MODEL_ROUTER`.
const DISPLAY_OPTION_MODEL_ROUTER: u64 = 3;

const MAX_MODEL_ID_BYTES: usize = 128;
const MAX_CATALOG_ENTRIES: usize = 1024;
/// `GetCliModelConfigs` returns the whole account catalog (600+ configs).
const MAX_MODEL_CONFIGS_BYTES: usize = 16 * 1024 * 1024;
/// OpenAI-routed models reject replayed tool-call ids past 40 chars.
const TOOL_CALL_ID_MAX_LENGTH: usize = 40;
/// Compactable history this large turns an opaque `invalid_argument` into
/// context overflow, so maintenance prunes instead of failing the turn.
const LARGE_HISTORY_RECOVERY_BYTES: usize = 512 * 1024;

// ChatMessageSource.
const CHAT_SOURCE_USER: u64 = 1;
const CHAT_SOURCE_SYSTEM: u64 = 2;
const CHAT_SOURCE_TOOL: u64 = 4;
// ChatMessageRequestType::CASCADE.
const REQUEST_TYPE_CASCADE: u64 = 5;
// ConversationalPlannerMode::DEFAULT.
const PLANNER_MODE_DEFAULT: u64 = 1;
// CacheControlType::EPHEMERAL.
const CACHE_CONTROL_EPHEMERAL: u64 = 1;
// StopReason::MAX_TOKENS (all others just stop the turn).
const STOP_REASON_MAX_TOKENS: u64 = 3;

/// Prefix for bare JWT-shaped session tokens; other keys (`sk-ws-…` legacy
/// included) go out as stored.
const DEVIN_SESSION_TOKEN_PREFIX: &str = "devin-session-token$";

fn encode_devin_credential(api_key: &str) -> String {
    let key = api_key.trim();
    if key.is_empty() || key.starts_with(DEVIN_SESSION_TOKEN_PREFIX) {
        return key.to_owned();
    }
    if key.split('.').count() == 3 {
        format!("{DEVIN_SESSION_TOKEN_PREFIX}{key}")
    } else {
        key.to_owned()
    }
}

fn devin_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

// ---------- minimal protobuf codec (only what the Cascade surface needs) ----

const WIRE_VARINT: u8 = 0;
const WIRE_64BIT: u8 = 1;
const WIRE_LENGTH: u8 = 2;
const WIRE_32BIT: u8 = 5;

fn proto_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn proto_key(out: &mut Vec<u8>, field: u32, wire: u8) {
    proto_varint(out, (u64::from(field) << 3) | u64::from(wire));
}

fn proto_varint_field(out: &mut Vec<u8>, field: u32, value: u64) {
    if value == 0 {
        return;
    }
    proto_key(out, field, WIRE_VARINT);
    proto_varint(out, value);
}

fn proto_bool_field(out: &mut Vec<u8>, field: u32, value: bool) {
    if !value {
        return;
    }
    proto_key(out, field, WIRE_VARINT);
    out.push(1);
}

fn proto_double_field(out: &mut Vec<u8>, field: u32, value: f64) {
    proto_key(out, field, WIRE_64BIT);
    out.extend_from_slice(&value.to_le_bytes());
}

fn proto_len_field(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    proto_key(out, field, WIRE_LENGTH);
    proto_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn proto_string_field(out: &mut Vec<u8>, field: u32, value: &str) {
    proto_len_field(out, field, value.as_bytes());
}

fn proto_message_field(out: &mut Vec<u8>, field: u32, value: Vec<u8>) {
    proto_len_field(out, field, &value);
}

fn proto_packed_varints(out: &mut Vec<u8>, field: u32, values: &[u64]) {
    if values.is_empty() {
        return;
    }
    let mut packed = Vec::with_capacity(values.len() * 2);
    for &value in values {
        proto_varint(&mut packed, value);
    }
    proto_len_field(out, field, &packed);
}

/// One decoded protobuf field: number and where its payload sits.
#[derive(Clone, Copy)]
struct ProtoField<'a> {
    number: u32,
    varint: u64,
    /// Length-delimited payload (field data for `WIRE_LENGTH`, all-zero for
    /// scalar wires which store the value in `varint`/fixed slices).
    bytes: &'a [u8],
}

struct ProtoCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_varint(&mut self) -> Option<u64> {
        let mut value = 0_u64;
        let mut shift = 0_u32;
        while self.pos < self.buf.len() {
            let byte = self.buf[self.pos];
            self.pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
        None
    }

    fn next(&mut self) -> Option<Option<ProtoField<'a>>> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let key = self.read_varint()?;
        let number = (key >> 3) as u32;
        let wire = (key & 0x07) as u8;
        let field = match wire {
            WIRE_VARINT => ProtoField {
                number,
                varint: self.read_varint()?,
                bytes: &[],
            },
            WIRE_64BIT => {
                let end = self.pos.checked_add(8)?;
                if end > self.buf.len() {
                    return Some(None);
                }
                let mut fixed = [0_u8; 8];
                fixed.copy_from_slice(&self.buf[self.pos..end]);
                self.pos = end;
                ProtoField {
                    number,
                    varint: u64::from_le_bytes(fixed),
                    bytes: &[],
                }
            }
            WIRE_LENGTH => {
                let length = self.read_varint()? as usize;
                let end = self.pos.checked_add(length)?;
                if end > self.buf.len() {
                    return Some(None);
                }
                let bytes = &self.buf[self.pos..end];
                self.pos = end;
                ProtoField {
                    number,
                    varint: 0,
                    bytes,
                }
            }
            WIRE_32BIT => {
                let end = self.pos.checked_add(4)?;
                if end > self.buf.len() {
                    return Some(None);
                }
                let mut fixed = [0_u8; 4];
                fixed.copy_from_slice(&self.buf[self.pos..end]);
                self.pos = end;
                ProtoField {
                    number,
                    varint: u64::from(u32::from_le_bytes(fixed)),
                    bytes: &[],
                }
            }
            _ => return Some(None),
        };
        Some(Some(field))
    }

    /// Iterate all fields; a malformed tail truncates the iteration rather
    /// than failing the whole message (protobuf decoders tolerate junk tags
    /// poorly, but a truncated frame shouldn't discard parsed fields).
    fn fields(&mut self) -> Vec<ProtoField<'a>> {
        let mut out = Vec::new();
        while let Some(field) = self.next() {
            match field {
                Some(field) => out.push(field),
                None => break,
            }
        }
        out
    }
}

impl ProtoField<'_> {
    fn string(&self) -> &str {
        std::str::from_utf8(self.bytes).unwrap_or("")
    }
}

// ---------- Cascade message encoders ----------

/// `Metadata` for released-CLI calls (GetUserJwt, AssignModel, GetChatMessage).
fn encode_cli_metadata(api_key: &str, user_jwt: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    proto_string_field(&mut out, 1, "devin-cli");
    proto_string_field(&mut out, 2, "3000.16.16"); // extension_version
    proto_string_field(&mut out, 3, &encode_devin_credential(api_key));
    proto_string_field(&mut out, 4, "en");
    proto_string_field(&mut out, 5, devin_os());
    proto_string_field(&mut out, 7, "3000.16.16"); // ide_version
    proto_string_field(&mut out, 12, "chisel"); // extension_name
    proto_string_field(&mut out, 21, user_jwt);
    proto_string_field(&mut out, 28, "chisel"); // ide_type
    out
}

/// `Metadata` for the dev-channel `GetCliModelConfigs` call.
fn encode_discovery_metadata(api_key: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(160);
    proto_string_field(&mut out, 1, "chisel");
    proto_string_field(&mut out, 2, "0.0.0-dev");
    proto_string_field(&mut out, 3, &encode_devin_credential(api_key));
    proto_string_field(&mut out, 4, "en");
    proto_string_field(&mut out, 5, devin_os());
    proto_string_field(&mut out, 7, "0.0.0-dev");
    proto_string_field(&mut out, 12, "chisel");
    proto_packed_varints(&mut out, 30, &DEVIN_SUPPORTED_MODEL_DISPLAYS);
    out
}


/// Message ids are `cascadeId\0index\0role` hashed, like the native client:
/// ids stay stable across content edits/history rebuilds.
fn deterministic_uuid(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 4122 variant + version nibble so the ids parse as UUIDs.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    deterministic_uuid_from_bytes(&bytes)
}
fn random_uuid() -> String {
    // Entropy source: a monotonic counter salted with pid + clock. Cascade ids
    // only need per-process uniqueness (thread/thread-of-execution markers).
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seed = format!(
        "devin\0{}\0{}\0{:?}\0{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::Instant::now(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos()),
    );
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    deterministic_uuid_from_bytes(&bytes)
}

fn deterministic_uuid_from_bytes(bytes: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

fn encode_image_data(media_type: &str, data: &str) -> Vec<u8> {
    let mut out = Vec::new();
    proto_string_field(&mut out, 1, data);
    proto_string_field(&mut out, 2, media_type);
    out
}

fn encode_tool_call(id: &str, name: &str, arguments_json: &str) -> Vec<u8> {
    let mut out = Vec::new();
    proto_string_field(&mut out, 1, id);
    proto_string_field(&mut out, 2, name);
    proto_string_field(&mut out, 3, arguments_json);
    out
}

/// Replayed ids may come from another provider; Cascade forwards them to the
/// backend serving the chat model, which rejects them opaquely when invalid.
/// Short ids with invalid punctuation are sanitized in place; oversized ids
/// (> 40 chars) keep a deterministic 16-hex SHA-256 suffix within 40 chars so
/// two foreign ids sharing a 40-char prefix never collide.
fn wire_tool_call_id(id: &str) -> String {
    let sanitized: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.len() <= TOOL_CALL_ID_MAX_LENGTH {
        return sanitized;
    }
    const HASH_LEN: usize = 16;
    let head_len = TOOL_CALL_ID_MAX_LENGTH - 1 - HASH_LEN;
    let digest = Sha256::digest(id.as_bytes());
    let mut hash = String::with_capacity(HASH_LEN);
    for byte in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hash, "{byte:02x}");
    }
    format!("{}_{hash}", &sanitized[..head_len])
}

/// Cascade's Gemini backend rejects JSON Schema type arrays such as
/// `["number", "null"]` with an opaque `invalid_argument`.
pub(super) fn scalarize_schema_types(schema: &mut Value) {
    match schema {
        Value::Object(fields) => {
            if let Some(Value::Array(types)) = fields.get("type") {
                let nullable = types.iter().any(|kind| kind == "null");
                let first = types.iter().find(|kind| *kind != "null").cloned();
                if let Some(first) = first {
                    fields.insert("type".into(), first);
                    if nullable {
                        fields.insert("nullable".into(), Value::Bool(true));
                    }
                }
            }
            fields.values_mut().for_each(scalarize_schema_types);
        }
        Value::Array(items) => items.iter_mut().for_each(scalarize_schema_types),
        _ => {}
    }
}

fn is_gemini_uid(uid: &str) -> bool {
    uid.starts_with("MODEL_GOOGLE_GEMINI_") || uid.to_ascii_lowercase().contains("gemini")
}

fn encode_prompt_cache_options() -> Vec<u8> {
    let mut out = Vec::new();
    proto_varint_field(&mut out, 1, CACHE_CONTROL_EPHEMERAL);
    out
}

struct ChatPromptParts {
    message_id: String,
    source: u64,
    prompt: String,
    thinking: String,
    signature: String,
    signature_type: String,
    tool_calls: Vec<Vec<u8>>,
    tool_call_id: String,
    tool_result_is_error: bool,
    images: Vec<Vec<u8>>,
}

fn encode_chat_message_prompt(parts: &ChatPromptParts) -> Vec<u8> {
    let mut out = Vec::new();
    proto_string_field(&mut out, 1, &parts.message_id);
    proto_varint_field(&mut out, 2, parts.source);
    proto_string_field(&mut out, 3, &parts.prompt);
    for call in &parts.tool_calls {
        proto_message_field(&mut out, 6, call.clone());
    }
    proto_string_field(&mut out, 7, &parts.tool_call_id);
    proto_bool_field(&mut out, 9, parts.tool_result_is_error);
    for image in &parts.images {
        proto_message_field(&mut out, 10, image.clone());
    }
    proto_string_field(&mut out, 11, &parts.thinking);
    proto_string_field(&mut out, 12, &parts.signature);
    proto_string_field(&mut out, 18, &parts.signature_type);
    out
}

fn encode_tool_definition(name: &str, description: &str, schema: &Value, strict: bool) -> Vec<u8> {
    let mut out = Vec::new();
    proto_string_field(&mut out, 1, name);
    proto_string_field(&mut out, 2, description);
    proto_string_field(&mut out, 3, &serde_json::to_string(schema).unwrap_or_default());
    proto_bool_field(&mut out, 12, strict);
    out
}

fn encode_completion_configuration(max_tokens: u64) -> Vec<u8> {
    let mut out = Vec::new();
    proto_varint_field(&mut out, 1, 1); // num_completions
    proto_varint_field(&mut out, 2, max_tokens);
    proto_varint_field(&mut out, 3, 400); // max_newlines, native client default
    proto_double_field(&mut out, 5, 1.0); // temperature
    proto_varint_field(&mut out, 7, 40); // top_k
    proto_double_field(&mut out, 8, f64::from(f32::from_bits(0x3f733333))); // fround(0.95)
    out
}

fn encode_tool_choice_auto() -> Vec<u8> {
    let mut out = Vec::new();
    proto_string_field(&mut out, 1, "auto"); // oneof choice { option_name = 1 }
    out
}

/// Fields of `GetChatMessageRequest` that precede auth: everything except
/// `metadata` (1), `chat_model_uid` (21) and `model_assignment_jwt` (26), which
/// the pre-request splices in once the fresh JWT/assignment exists.
#[derive(Clone, Copy)]
struct DevinBodyDigestContext {
    system_sha256: [u8; 32],
    tools_sha256: [u8; 32],
    messages_sha256: [u8; 32],
    max_output_tokens: u32,
    parallel_tool_calls: bool,
    include_prompt_cache: bool,
}

fn compute_devin_body_digest(
    ctx: &DevinBodyDigestContext,
    chat_model_uid: &str,
    reasoning_effort: Option<&str>,
) -> [u8; 32] {
    let mut body_hasher = Sha256::new();
    body_hasher.update(b"devin-body-v1\n");
    sha256_len_bytes(&mut body_hasher, chat_model_uid.as_bytes());
    sha256_len_bytes(
        &mut body_hasher,
        reasoning_effort.unwrap_or("").as_bytes(),
    );
    body_hasher.update(ctx.max_output_tokens.to_le_bytes());
    body_hasher.update([
        u8::from(ctx.parallel_tool_calls),
        u8::from(ctx.include_prompt_cache),
    ]);
    body_hasher.update(ctx.system_sha256);
    body_hasher.update(ctx.tools_sha256);
    body_hasher.update(ctx.messages_sha256);
    body_hasher.finalize().into()
}

struct PendingChatBody {
    /// Already-framed Connect envelope of the full request minus auth fields.
    body: Vec<u8>,
    /// chat_model_uid that goes out once auth lands (assigned uid for routers).
    chat_model_uid: String,
    /// Whether this request should run through AssignModel (false when overridden
    /// to a concrete fast sibling such as `swe-1-6-fast`).
    use_model_router: bool,
    /// Router prompt for AssignModel; only Some for `model_router` models.
    router_prompt: Vec<u8>,
    /// Cascade thread id shared by AssignModel and GetChatMessage.
    cascade_id: String,
    /// Encoded once the chat uid is final: Gemini needs scalar schema types.
    /// Shared with [`ToolsMemo`] while the tool list stays the same.
    tools: Arc<[Value]>,
    /// [`tools_fingerprint`] of `tools`, the key of the encoded-tools memo.
    tools_fp: u64,
    /// Compactable history byte count captured when this request was prepared.
    history_bytes: usize,
    /// Precomputed component byte accounting (avoids building a full JSON summary).
    components: super::ProviderRequestComponents,
    /// Precomputed system + tools prefix fingerprints.
    stable_prefixes: super::ProviderRequestFingerprints,
    /// Per-message fingerprints captured from the incremental prefix cache.
    input_item_hashes: Vec<u64>,
    /// Deterministic 256-bit digest of the logical request body for cache keys.
    body_digest: [u8; 32],
    /// Pre-hashed inputs for recomputing `body_digest` in `with_model_override`.
    digest_ctx: DevinBodyDigestContext,
}

#[derive(Clone)]
struct CachedDevinJwt {
    user_jwt: String,
    base_url: String,
    expires_at: Instant,
    /// Soft refresh threshold (stale-while-revalidate): returning the still-valid
    /// token immediately while refreshing asynchronously in the background.
    refresh_after: Instant,
}

#[derive(Clone, Copy)]
enum JwtFailureKind {
    Http(u16),
    Transport { safe_to_retry: bool },
    InvalidResponse,
}

impl JwtFailureKind {
    fn from_error(err: &ProviderError) -> (Self, String) {
        match err {
            ProviderError::Http { status, message, .. } => {
                (Self::Http(*status), message.clone())
            }
            ProviderError::Transport {
                safe_to_retry,
                message,
            } => (
                Self::Transport {
                    safe_to_retry: *safe_to_retry,
                },
                message.clone(),
            ),
            ProviderError::InvalidResponse { message } | ProviderError::Remote { message } => {
                (Self::InvalidResponse, message.clone())
            }
            other => (Self::InvalidResponse, format!("{other:?}")),
        }
    }

    fn into_error(self, message: String) -> ProviderError {
        match self {
            Self::Http(status) => ProviderError::Http {
                status,
                retry_after: None,
                message,
            },
            Self::Transport { safe_to_retry } => ProviderError::Transport {
                safe_to_retry,
                message,
            },
            Self::InvalidResponse => ProviderError::InvalidResponse { message },
        }
    }
}

#[derive(Clone)]
enum JwtInflightState {
    Pending,
    Ready { user_jwt: String, base_url: String },
    Failed {
        kind: JwtFailureKind,
        message: String,
    },
}

type JwtInflightSender = Arc<tokio::sync::watch::Sender<JwtInflightState>>;
type JwtInflightMap = Mutex<HashMap<[u8; 32], JwtInflightSender>>;

static JWT_CACHE: OnceLock<Mutex<HashMap<[u8; 32], CachedDevinJwt>>> = OnceLock::new();
static JWT_INFLIGHT: OnceLock<JwtInflightMap> = OnceLock::new();

struct JwtInflightGuard {
    key: [u8; 32],
    tx: JwtInflightSender,
    outcome: Option<JwtInflightState>,
}

impl JwtInflightGuard {
    fn set_result(&mut self, result: &Result<(String, String), ProviderError>) {
        self.outcome = Some(match result {
            Ok((user_jwt, base_url)) => JwtInflightState::Ready {
                user_jwt: user_jwt.clone(),
                base_url: base_url.clone(),
            },
            Err(err) => {
                let (kind, message) = JwtFailureKind::from_error(err);
                JwtInflightState::Failed { kind, message }
            }
        });
    }
}

impl Drop for JwtInflightGuard {
    fn drop(&mut self) {
        if let Some(map) = JWT_INFLIGHT.get() {
            let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.tx))
            {
                guard.remove(&self.key);
            }
        }
        let state = self.outcome.take().unwrap_or_else(|| JwtInflightState::Failed {
            kind: JwtFailureKind::Transport { safe_to_retry: true },
            message: "Devin auth request cancelled".into(),
        });
        let _ = self.tx.send(state);
    }
}

fn jwt_refresh_after(now: Instant, ttl: Duration) -> Instant {
    let margin = Duration::from_secs(90);
    let three_quarters = ttl.mul_f64(0.75);
    let soft = ttl.saturating_sub(margin).min(three_quarters);
    if soft.is_zero() {
        now + ttl
    } else {
        now + soft
    }
}

fn jwt_cache_key(endpoint: &str, api_key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(endpoint.as_bytes());
    hasher.update(b"\0");
    hasher.update(api_key.as_bytes());
    hasher.finalize().into()
}

fn decode_base64url_segment(segment: &str) -> Option<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'-' | b'+' => Some(62),
            b'_' | b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = segment
        .bytes()
        .filter(|&b| b != b'=')
        .map(val)
        .collect::<Option<_>>()?;
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return None;
        }
        out.push((chunk[0] << 2) | (chunk[1] >> 4));
        if chunk.len() >= 3 {
            out.push((chunk[1] << 4) | (chunk[2] >> 2));
        }
        if chunk.len() >= 4 {
            out.push((chunk[2] << 6) | chunk[3]);
        }
    }
    Some(out)
}

fn jwt_cache_ttl(jwt: &str) -> Duration {
    const DEFAULT_TTL: Duration = Duration::from_secs(300);
    jwt_exp_cache_ttl(jwt).unwrap_or(DEFAULT_TTL)
}

/// Cache lifetime derived from the JWT's own `exp` (minus a safety margin,
/// capped at 15 min); `None` when the token carries no readable `exp`.
fn jwt_exp_cache_ttl(jwt: &str) -> Option<Duration> {
    const SAFETY_MARGIN_SECS: u64 = 60;
    let payload = jwt.split('.').nth(1).and_then(decode_base64url_segment)?;
    let json = serde_json::from_slice::<Value>(&payload).ok()?;
    let exp = json.get("exp").and_then(Value::as_u64)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let remaining = exp.saturating_sub(now);
    if remaining <= SAFETY_MARGIN_SECS {
        return Some(Duration::ZERO);
    }
    Some(Duration::from_secs(
        (remaining - SAFETY_MARGIN_SECS).clamp(30, 900),
    ))
}

/// AssignModel result reused while its assignment JWT is valid.
#[derive(Clone)]
struct CachedAssignment {
    cascade_id: String,
    model_uid: String,
    assignment_jwt: String,
    expires_at: Instant,
}

/// Process-wide memo of router assignments so multi-turn sessions sharing a
/// `cascade_id` avoid repeating `AssignModel` when their adapter is rebuilt.
#[derive(Default)]
struct AssignmentMemo {
    entries: Mutex<HashMap<[u8; 32], CachedAssignment>>,
}

static GLOBAL_ASSIGNMENTS: OnceLock<Arc<AssignmentMemo>> = OnceLock::new();

fn global_assignments() -> Arc<AssignmentMemo> {
    Arc::clone(GLOBAL_ASSIGNMENTS.get_or_init(|| Arc::new(AssignmentMemo::default())))
}

const MAX_MEMOIZED_ASSIGNMENTS: usize = 64;

impl AssignmentMemo {
    /// Bound to the credential scope (not the short-lived rotating `user_jwt`)
    /// so background JWT refresh never invalidates warm router assignments.
    fn key(auth_scope: &[u8; 32], pending: &PendingChatBody) -> [u8; 32] {
        let (cascade_id, router_uid, router_prompt) = (
            pending.cascade_id.as_str(),
            pending.chat_model_uid.as_str(),
            pending.router_prompt.as_slice(),
        );
        let mut hasher = Sha256::new();
        hasher.update(b"slim-devin-assign-v2\0");
        hasher.update(auth_scope);
        hasher.update(b"\0");
        hasher.update(cascade_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(router_uid.as_bytes());
        hasher.update(b"\0");
        hasher.update(router_prompt);
        hasher.finalize().into()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<[u8; 32], CachedAssignment>> {
        self.entries.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn get(&self, key: &[u8; 32]) -> Option<(String, String)> {
        let mut guard = self.lock();
        let entry = guard.get(key)?;
        if Instant::now() < entry.expires_at {
            return Some((entry.model_uid.clone(), entry.assignment_jwt.clone()));
        }
        guard.remove(key);
        None
    }

    /// Stores an assignment only when its JWT declares a usable `exp`.
    fn insert(&self, key: [u8; 32], cascade_id: &str, model_uid: &str, assignment_jwt: &str) {
        let Some(ttl) = jwt_exp_cache_ttl(assignment_jwt).filter(|ttl| !ttl.is_zero()) else {
            return;
        };
        let now = Instant::now();
        let mut guard = self.lock();
        if guard.len() >= MAX_MEMOIZED_ASSIGNMENTS {
            guard.retain(|_, entry| entry.expires_at > now);
            if guard.len() >= MAX_MEMOIZED_ASSIGNMENTS {
                guard.clear();
            }
        }
        guard.insert(
            key,
            CachedAssignment {
                cascade_id: cascade_id.to_owned(),
                model_uid: model_uid.to_owned(),
                assignment_jwt: assignment_jwt.to_owned(),
                expires_at: now + ttl,
            },
        );
    }

    fn clear_cascade(&self, cascade_id: &str) {
        self.lock()
            .retain(|_, entry| entry.cascade_id != cascade_id);
    }
}

fn jwt_cache_key_hex(key: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in key {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn should_persist_jwt_for_endpoint(endpoint: &str) -> bool {
    endpoint.starts_with("https://") && !super::is_loopback_url(endpoint)
}

fn devin_jwt_disk_cache_path() -> Option<std::path::PathBuf> {
    if let Ok(home) = std::env::var("SLIM_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(std::path::PathBuf::from(trimmed).join("devin-jwt-cache.json"));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())?;
    Some(std::path::PathBuf::from(home).join(".slim").join("devin-jwt-cache.json"))
}

#[derive(serde::Deserialize, serde::Serialize)]
struct PersistedDevinJwtEntry {
    user_jwt: String,
    base_url: String,
    expires_at_unix: u64,
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct PersistedDevinJwtFile {
    version: u32,
    entries: HashMap<String, PersistedDevinJwtEntry>,
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn load_persisted_jwt_file(path: &std::path::Path) -> PersistedDevinJwtFile {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return PersistedDevinJwtFile {
            version: 1,
            entries: HashMap::new(),
        };
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 256 * 1024 {
        return PersistedDevinJwtFile {
            version: 1,
            entries: HashMap::new(),
        };
    }
    let Ok(bytes) = std::fs::read(path) else {
        return PersistedDevinJwtFile {
            version: 1,
            entries: HashMap::new(),
        };
    };
    serde_json::from_slice::<PersistedDevinJwtFile>(&bytes)
        .ok()
        .filter(|doc| doc.version == 1)
        .unwrap_or(PersistedDevinJwtFile {
            version: 1,
            entries: HashMap::new(),
        })
}

fn write_persisted_jwt_file(path: &std::path::Path, doc: &PersistedDevinJwtFile) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(doc) else {
        return;
    };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = parent.join(format!(".devin-jwt-cache-{}-{nonce}.tmp", std::process::id()));
    #[cfg(unix)]
    let write_res = {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut file| file.write_all(&bytes))
    };
    #[cfg(not(unix))]
    let write_res = std::fs::write(&tmp, &bytes);
    if write_res.is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    } else {
        let _ = std::fs::remove_file(&tmp);
    }
}

static JWT_DISK_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static JWT_DISK_GENERATIONS: OnceLock<Mutex<HashMap<[u8; 32], u64>>> = OnceLock::new();
static NEXT_JWT_DISK_GEN: AtomicU64 = AtomicU64::new(1);

fn bump_jwt_gen(key: &[u8; 32]) -> u64 {
    let gen = NEXT_JWT_DISK_GEN.fetch_add(1, Ordering::Relaxed);
    let mut map = JWT_DISK_GENERATIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if map.len() > 128 {
        map.clear();
    }
    map.insert(*key, gen);
    gen
}

fn current_jwt_gen(key: &[u8; 32]) -> Option<u64> {
    JWT_DISK_GENERATIONS
        .get()?
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .copied()
}

fn persist_jwt_to_disk_gen(
    key: &[u8; 32],
    expected_gen: u64,
    user_jwt: &str,
    base_url: &str,
    ttl: Duration,
) {
    let Some(path) = devin_jwt_disk_cache_path() else {
        return;
    };
    persist_jwt_to_disk_gen_at(&path, key, expected_gen, user_jwt, base_url, ttl);
}

fn persist_jwt_to_disk_gen_at(
    path: &std::path::Path,
    key: &[u8; 32],
    expected_gen: u64,
    user_jwt: &str,
    base_url: &str,
    ttl: Duration,
) {
    let now = now_unix_secs();
    let expires_at_unix = now.saturating_add(ttl.as_secs());
    let _guard = JWT_DISK_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // Reject queued writes whose JWT was invalidated before reaching disk (`AG-5`).
    if current_jwt_gen(key) != Some(expected_gen) {
        return;
    }
    let mut doc = load_persisted_jwt_file(path);
    doc.version = 1;
    doc.entries.retain(|_, entry| entry.expires_at_unix > now);
    if doc.entries.len() >= 16 {
        doc.entries.clear();
    }
    doc.entries.insert(
        jwt_cache_key_hex(key),
        PersistedDevinJwtEntry {
            user_jwt: user_jwt.to_owned(),
            base_url: base_url.to_owned(),
            expires_at_unix,
        },
    );
    write_persisted_jwt_file(path, &doc);
}

fn remove_persisted_jwt_from_disk(key: &[u8; 32]) {
    let Some(path) = devin_jwt_disk_cache_path() else {
        return;
    };
    let _guard = JWT_DISK_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut doc = load_persisted_jwt_file(&path);
    if doc.entries.remove(&jwt_cache_key_hex(key)).is_some() {
        write_persisted_jwt_file(&path, &doc);
    }
}

fn load_jwt_from_disk_into_cache(key: &[u8; 32]) -> Option<(String, String, bool)> {
    let path = devin_jwt_disk_cache_path()?;
    let gen_before = current_jwt_gen(key);
    let doc = {
        let _guard = JWT_DISK_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        load_persisted_jwt_file(&path)
    };
    if current_jwt_gen(key) != gen_before {
        return None;
    }
    let entry = doc.entries.get(&jwt_cache_key_hex(key))?;
    let now_unix = now_unix_secs();
    let remaining_secs = entry.expires_at_unix.saturating_sub(now_unix);
    if remaining_secs < 15 {
        return None;
    }
    let ttl = Duration::from_secs(remaining_secs.min(900));
    let now = Instant::now();
    let refresh_after = jwt_refresh_after(now, ttl);
    let needs_refresh = remaining_secs <= 90;
    let cache = JWT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(
        *key,
        CachedDevinJwt {
            user_jwt: entry.user_jwt.clone(),
            base_url: entry.base_url.clone(),
            expires_at: now + ttl,
            refresh_after,
        },
    );
    Some((entry.user_jwt.clone(), entry.base_url.clone(), needs_refresh))
}

fn spawn_remove_persisted_jwt(key: [u8; 32]) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(move || remove_persisted_jwt_from_disk(&key));
    } else {
        remove_persisted_jwt_from_disk(&key);
    }
}

fn invalidate_cached_jwt_key(key: &[u8; 32], persist_on_disk: bool) {
    bump_jwt_gen(key);
    if let Some(cache) = JWT_CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(key);
    }
    if persist_on_disk {
        spawn_remove_persisted_jwt(*key);
    }
}

fn invalidate_cached_jwt(endpoint: &str, api_key: &str) {
    let key = jwt_cache_key(endpoint, api_key);
    invalidate_cached_jwt_key(&key, should_persist_jwt_for_endpoint(endpoint));
}

fn lookup_cached_jwt_ram(endpoint: &str, api_key: &str) -> Option<(String, String, bool)> {
    let key = jwt_cache_key(endpoint, api_key);
    let cache = JWT_CACHE.get()?;
    let guard = cache.lock().unwrap_or_else(|error| error.into_inner());
    let entry = guard.get(&key)?;
    let now = Instant::now();
    if now < entry.expires_at {
        return Some((
            entry.user_jwt.clone(),
            entry.base_url.clone(),
            now >= entry.refresh_after,
        ));
    }
    None
}

async fn lookup_cached_jwt_async(endpoint: &str, api_key: &str) -> Option<(String, String, bool)> {
    if let Some(hit) = lookup_cached_jwt_ram(endpoint, api_key) {
        return Some(hit);
    }
    if should_persist_jwt_for_endpoint(endpoint) {
        let key = jwt_cache_key(endpoint, api_key);
        return tokio::task::spawn_blocking(move || load_jwt_from_disk_into_cache(&key))
            .await
            .ok()
            .flatten();
    }
    None
}

fn trigger_background_jwt_refresh(endpoint: &str, api_key: &str) {
    const REFRESH_COOLDOWN: Duration = Duration::from_secs(30);
    static REFRESHING: OnceLock<Mutex<HashMap<[u8; 32], Instant>>> = OnceLock::new();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let key = jwt_cache_key(endpoint, api_key);
    let now = Instant::now();
    {
        let mut guard = REFRESHING
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&key)
            .is_some_and(|last| now.saturating_duration_since(*last) < REFRESH_COOLDOWN)
        {
            return;
        }
        guard.insert(key, now);
    }
    let Ok(client) = super::shared_http_client(super::PRODUCTION_CONNECT_TIMEOUT) else {
        return;
    };
    let endpoint = endpoint.trim_end_matches('/').to_owned();
    let api_key = api_key.to_owned();
    handle.spawn(async move {
        if let Ok(adapter) = DevinAdapter::new(&endpoint, DEVIN_DEFAULT_MODEL, &api_key, None) {
            let _ = adapter.resolve_user_jwt(&client, true, true).await;
        }
    });
}

/// Warms Devin's short-lived user JWT (and the target chat host's HTTP/2
/// connection) while the user types or while catalog, MCP and workspace setup
/// run. Errors only retry on the authoritative request.
pub fn prewarm_devin_auth(endpoint: &str, api_key: &str, connect: Duration) {
    const PREWARM_COOLDOWN: Duration = Duration::from_secs(60);
    static WARMING: OnceLock<Mutex<HashMap<[u8; 32], Instant>>> = OnceLock::new();
    if api_key.trim().is_empty() {
        return;
    }
    if let Some((_, base_url, needs_refresh)) = lookup_cached_jwt_ram(endpoint, api_key) {
        // Warm the true resolved chat host (`custom_api_server_url` or default)
        // immediately without firing a redundant `GetUserJwt` RPC.
        super::prewarm_connection(&base_url, connect);
        if needs_refresh {
            trigger_background_jwt_refresh(endpoint, api_key);
        }
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let key = jwt_cache_key(endpoint, api_key);
    let now = Instant::now();
    {
        let mut warming = WARMING
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if warming
            .get(&key)
            .is_some_and(|last| now.saturating_duration_since(*last) < PREWARM_COOLDOWN)
        {
            return;
        }
        warming.insert(key, now);
    }
    let Ok(client) = super::shared_http_client(connect) else {
        return;
    };
    let endpoint = endpoint.trim_end_matches('/').to_owned();
    let api_key = api_key.to_owned();
    handle.spawn(async move {
        let result = match DevinAdapter::new(&endpoint, DEVIN_DEFAULT_MODEL, &api_key, None) {
            Ok(adapter) => adapter.resolve_user_jwt(&client, false, true).await.map(|_| ()),
            Err(error) => Err(error),
        };
        if result.is_err() {
            if let Some(warming) = WARMING.get() {
                warming
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&key);
            }
        }
    });
}

/// Text and images of a user/tool turn: blocks replace `content` when present.
fn message_text_and_images(message: &ProviderMessage) -> (String, Vec<Vec<u8>>) {
    let mut prompt = String::new();
    let mut images = Vec::new();
    for block in &message.content_blocks {
        match block {
            super::ProviderContentBlock::Text(text) => prompt.push_str(text),
            super::ProviderContentBlock::Image { media_type, data } => {
                images.push(encode_image_data(media_type, data));
            }
            _ => {}
        }
    }
    if message.content_blocks.is_empty() {
        prompt.clone_from(&message.content);
    }
    (prompt, images)
}

#[cfg(test)]
fn build_chat_prompts(adapter: &DevinAdapter, messages: &[ProviderMessage]) -> Vec<ChatPromptParts> {
    let cascade_id = adapter.cascade_id.as_str();
    let mut prompts = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message.role.as_str() {
            "user" | "system" | "developer" => {
                let (mut prompt, images) = message_text_and_images(message);
                if index == 0 && message.role == "user" {
                    if let Some((snapshot, user_and_dynamic)) =
                        super::split_shared_workspace_snapshot(&prompt)
                    {
                        prompt = format!("{snapshot}\n\n{user_and_dynamic}");
                    }
                }
                prompts.push(ChatPromptParts {
                    message_id: deterministic_uuid(&format!(
                        "{cascade_id}\0{index}\0{}",
                        message.role
                    )),
                    source: CHAT_SOURCE_USER,
                    prompt,
                    thinking: String::new(),
                    signature: String::new(),
                    signature_type: String::new(),
                    tool_calls: Vec::new(),
                    tool_call_id: String::new(),
                    tool_result_is_error: false,
                    images,
                });
            }
            "assistant" => {
                let tool_calls = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        encode_tool_call(&wire_tool_call_id(&call.id), &call.name, &call.arguments)
                    })
                    .collect::<Vec<_>>();
                let reasoning = message
                    .chat_reasoning
                    .as_ref()
                    .filter(|state| state.belongs_to(adapter));
                let thinking = reasoning.map(|state| state.content.clone()).unwrap_or_default();
                let signature = reasoning
                    .and_then(|state| state.details.first())
                    .and_then(|detail| detail.get("signature"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if message.content.is_empty()
                    && thinking.is_empty()
                    && signature.is_empty()
                    && tool_calls.is_empty()
                {
                    continue;
                }
                prompts.push(ChatPromptParts {
                    message_id: deterministic_uuid(&format!(
                        "{cascade_id}\0{index}\0assistant"
                    )),
                    source: CHAT_SOURCE_SYSTEM,
                    prompt: message.content.clone(),
                    thinking,
                    signature,
                    signature_type: String::new(),
                    tool_calls,
                    tool_call_id: String::new(),
                    tool_result_is_error: false,
                    images: Vec::new(),
                });
            }
            "tool" => {
                let tool_call_id =
                    wire_tool_call_id(message.tool_call_id.as_deref().unwrap_or_default());
                let (prompt, images) = message_text_and_images(message);
                prompts.push(ChatPromptParts {
                    message_id: deterministic_uuid(&format!(
                        "{cascade_id}\0{index}\0tool\0{tool_call_id}"
                    )),
                    source: CHAT_SOURCE_TOOL,
                    prompt,
                    thinking: String::new(),
                    signature: String::new(),
                    signature_type: String::new(),
                    tool_calls: Vec::new(),
                    tool_call_id,
                    tool_result_is_error: false,
                    images,
                });
            }
            _ => {}
        }
    }
    prompts
}

/// Encoded size of the history compaction can shrink: everything before the
/// active user turn, because the system prompt and tools never get smaller.
#[cfg(test)]
fn compactable_history_bytes(messages: &[ProviderMessage], prompts: &[ChatPromptParts]) -> usize {
    let active_tail = match messages.last().map(|message| message.role.as_str()) {
        Some("user") => 1,
        Some("developer") => messages
            .iter()
            .rev()
            .take_while(|message| matches!(message.role.as_str(), "user" | "developer"))
            .count(),
        _ => 0,
    };
    prompts[..prompts.len().saturating_sub(active_tail)]
        .iter()
        .map(|parts| encode_chat_message_prompt(parts).len())
        .sum()
}

// ---------- catalog ----------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DevinModel {
    pub id: &'static str,
    pub name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub accepts_images: bool,
    /// Uids the server routes through `AssignModel` rather than serving.
    pub model_router: bool,
}

/// Bundled seed: the two SWE-1.6 lanes must resolve at boot; discovery then
/// replaces them. Cascade's catalog is account-scoped, so nothing else is baked
/// in. Both lanes ignore inline images despite advertising `supports_images`.
const MODELS: &[DevinModel] = &[
    DevinModel {
        id: "swe-1-6-fast",
        name: "SWE-1.6 Fast",
        context_window: 200_000,
        max_output_tokens: 128_000,
        accepts_images: false,
        model_router: false,
    },
    DevinModel {
        id: "swe-1-6",
        name: "SWE-1.6",
        context_window: 200_000,
        max_output_tokens: 128_000,
        accepts_images: false,
        model_router: false,
    },
];

pub fn devin_models() -> &'static [DevinModel] {
    MODELS
}

pub fn devin_model(id: &str) -> Option<&'static DevinModel> {
    MODELS.iter().find(|model| model.id == id)
}

/// The Cascade catalog is account-scoped; any well-formed uid may be served
/// (upstream `GetCliModelConfigs` decides entitlement), so the check is shape
/// only — like the OpenCode gateways' bare-id rule.
pub fn is_devin_model_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_MODEL_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'/'))
}

/// Devin composite Fusion pairing ids (`fusion-*`), excluded from Slim's catalog.
pub fn is_fusion_devin_model_id(id: &str) -> bool {
    id.trim()
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"fusion-"))
}

/// Whether `model` is a server-side router uid that must go through
/// `AssignModel`. Known routers (`adaptive`, `subagent-*`) are handled without
/// a catalog; harness-backed composites (`fusion-*`) are valid chat uids and
/// stay direct.
pub fn is_devin_router_model(model: &str) -> bool {
    model == "adaptive" || model.starts_with("subagent-") || model == "auto"
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DevinCatalogEntry {
    pub id: String,
    pub name: String,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub accepts_images: bool,
    /// Server router uid (AssignModel before GetChatMessage).
    pub model_router: bool,
    /// Account default (`default_override_model_config.model_uid`).
    pub default: bool,
    /// `chat_model_uid` when it differs from `id`: a family's default lane or a
    /// Fusion pairing's lead (the composite uid itself is never servable).
    pub request_model: Option<String>,
    /// Family lanes as `(effort, wire uid)`, lowest effort first.
    pub effort_routes: Vec<(String, String)>,
    pub parallel_tool_calls: bool,
}

impl DevinCatalogEntry {
    /// The wire uid serving this model at `effort`.
    pub fn chat_model_uid(&self, effort: Option<&str>) -> &str {
        effort
            .and_then(|effort| {
                self.effort_routes
                    .iter()
                    .find(|(route, _)| route == effort)
                    .map(|(_, uid)| uid.as_str())
            })
            .or(self.request_model.as_deref())
            .unwrap_or(&self.id)
    }
}

#[derive(Deserialize)]
struct DevinModelsDocument {
    #[serde(default)]
    models: Vec<DevinCatalogEntrySerde>,
}

#[derive(Deserialize)]
struct DevinCatalogEntrySerde {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    accepts_images: bool,
    #[serde(default)]
    model_router: bool,
    #[serde(default)]
    default: bool,
    #[serde(default)]
    request_model: Option<String>,
    #[serde(default)]
    effort_routes: Vec<(String, String)>,
    #[serde(default)]
    parallel_tool_calls: bool,
}

/// Parse a cached `~/.slim/devin-models.json` snapshot.
pub fn parse_devin_models_json(bytes: &[u8]) -> Result<Vec<DevinCatalogEntry>, ProviderError> {
    let invalid = |message: &str| ProviderError::InvalidResponse {
        message: format!("Devin catalog {message}"),
    };
    if bytes.len() > MAX_CATALOG_BYTES {
        return Err(invalid("exceeds its bound"));
    }
    let document: DevinModelsDocument =
        serde_json::from_slice(bytes).map_err(|_| invalid("schema is invalid"))?;
    if document.models.len() > MAX_CATALOG_ENTRIES {
        return Err(invalid("exceeds its model bound"));
    }
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for entry in document.models {
        if !is_devin_model_id(&entry.id) || is_fusion_devin_model_id(&entry.id) {
            continue;
        }
        if !seen.insert(entry.id.clone()) {
            return Err(invalid("contains a duplicate model id"));
        }
        let known = devin_model(&entry.id);
        entries.push(DevinCatalogEntry {
            name: entry
                .name
                .filter(|name| !name.is_empty())
                .or_else(|| known.map(|model| model.name.to_owned()))
                .unwrap_or_else(|| entry.id.clone()),
            context_window: entry
                .context_window
                .or_else(|| known.map(|model| model.context_window))
                .unwrap_or(200_000)
                .max(1),
            max_output_tokens: entry
                .max_output_tokens
                .or_else(|| known.map(|model| model.max_output_tokens))
                .unwrap_or(super::DEFAULT_MAX_OUTPUT_TOKENS)
                .max(1),
            accepts_images: entry.accepts_images,
            model_router: entry.model_router || is_devin_router_model(&entry.id),
            default: entry.default,
            request_model: entry.request_model.filter(|m| !m.is_empty()),
            effort_routes: entry.effort_routes,
            parallel_tool_calls: entry.parallel_tool_calls,
            id: entry.id,
        });
    }
    Ok(entries)
}

/// Serialize entries for `~/.slim/devin-models.json` (`{version, models:[…]}`).
pub fn encode_devin_models_json(entries: &[DevinCatalogEntry]) -> Vec<u8> {
    let models = entries
        .iter()
        .map(|entry| {
            let mut obj = json!({
                "id": entry.id,
                "name": entry.name,
                "context_window": entry.context_window,
                "max_output_tokens": entry.max_output_tokens,
                "accepts_images": entry.accepts_images,
                "model_router": entry.model_router,
                "default": entry.default,
                "parallel_tool_calls": entry.parallel_tool_calls,
            });
            if let Some(request_model) = &entry.request_model {
                obj["request_model"] = json!(request_model);
            }
            if !entry.effort_routes.is_empty() {
                obj["effort_routes"] = json!(entry.effort_routes);
            }
            obj
        })
        .collect::<Vec<_>>();
    serde_json::to_vec_pretty(&json!({ "version": 1, "models": models }))
        .unwrap_or_else(|_| b"{}".to_vec())
}

#[derive(Default)]
struct ModelFamily {
    label: String,
    /// `(key, value.order, value.name)`.
    entries: Vec<(String, u64, String)>,
    is_default: bool,
}

/// Normalized view of one `ClientModelConfig` (fields Slim uses).
#[derive(Default)]
struct ClientModelConfig {
    label: String,
    disabled: bool,
    supports_images: bool,
    model_uid: String,
    max_tokens: i64,
    info_max_output_tokens: i64,
    info_max_tokens: i64,
    info_display_option: u64,
    info_is_model_router: bool,
    /// ModelInfo.harness_uids = 20 (repeated): harness-backed composites
    /// (`fusion-*`) are valid chat uids themselves — only routers WITHOUT
    /// harnesses take the AssignModel path (omp: composites 404 there).
    info_has_harness_uids: bool,
    /// ModelFeatures.supports_images = 11 when `model_features` is present;
    /// it outranks the config-level flag.
    feature_images: Option<bool>,
    feature_parallel_tools: bool,
    family: Option<ModelFamily>,
    is_default_in_family: bool,
}

fn decode_model_features(bytes: &[u8], config: &mut ClientModelConfig) {
    let mut images = false;
    for feature in ProtoCursor::new(bytes).fields() {
        match feature.number {
            11 => images = feature.varint != 0,
            21 => config.feature_parallel_tools = feature.varint != 0,
            _ => {}
        }
    }
    config.feature_images = Some(images);
}

fn decode_model_family(bytes: &[u8]) -> ModelFamily {
    let mut family = ModelFamily::default();
    for field in ProtoCursor::new(bytes).fields() {
        match field.number {
            1 => field.string().clone_into(&mut family.label),
            2 => {
                let mut key = String::new();
                let mut value = None;
                for entry in ProtoCursor::new(field.bytes).fields() {
                    match entry.number {
                        1 => entry.string().clone_into(&mut key),
                        2 => {
                            let (mut order, mut name) = (0, String::new());
                            for part in ProtoCursor::new(entry.bytes).fields() {
                                match part.number {
                                    1 => order = part.varint,
                                    2 => part.string().clone_into(&mut name),
                                    _ => {}
                                }
                            }
                            value = Some((order, name));
                        }
                        _ => {}
                    }
                }
                if let Some((order, name)) = value {
                    family.entries.push((key, order, name));
                }
            }
            3 => family.is_default = field.varint != 0,
            _ => {}
        }
    }
    family
}

fn decode_client_model_config(bytes: &[u8]) -> ClientModelConfig {
    let mut config = ClientModelConfig::default();
    for field in ProtoCursor::new(bytes).fields() {
        match field.number {
            1 => field.string().clone_into(&mut config.label),
            4 => config.disabled = field.varint != 0,
            5 => config.supports_images = field.varint != 0,
            18 => config.max_tokens = field.varint as i64,
            22 => field.string().clone_into(&mut config.model_uid),
            23 => {
                for info in ProtoCursor::new(field.bytes).fields() {
                    match info.number {
                        4 => config.info_max_tokens = info.varint as i64,
                        6 => decode_model_features(info.bytes, &mut config),
                        13 => config.info_max_output_tokens = info.varint as i64,
                        20 => config.info_has_harness_uids = true,
                        22 => config.info_display_option = info.varint,
                        25 => config.info_is_model_router = info.varint != 0,
                        _ => {}
                    }
                }
            }
            30 => config.family = Some(decode_model_family(field.bytes)),
            31 => config.is_default_in_family = field.varint != 0,
            _ => {}
        }
    }
    config
}

/// Effort ladder, lowest first; `off` routes a no-thinking lane.
const FAMILY_EFFORTS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

fn family_effort(name: &str) -> Option<&'static str> {
    let name: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match name.as_str() {
        "none" | "nothinking" => Some("off"),
        "minimal" => Some("minimal"),
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

/// Lowercase, with every non-alphanumeric run collapsed to `separator`.
fn slug(input: &str, separator: char) -> String {
    let mut out = String::with_capacity(input.len());
    for c in input.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with(separator) {
            out.push(separator);
        }
    }
    out.truncate(out.trim_end_matches(separator).len());
    out
}

/// One server-declared family lane: fast service and 1M context are separate
/// logical models, and reasoning effort is the lane's only selectable axis.
struct FamilyLane {
    id: String,
    name: String,
    members: Vec<String>,
    default_member: Option<String>,
    routing: BTreeMap<&'static str, String>,
}

fn collect_family_lane(lanes: &mut Vec<FamilyLane>, config: &ClientModelConfig, uid: &str) {
    let Some(family) = &config.family else {
        return;
    };
    let label = family.label.trim();
    if label.is_empty() {
        return;
    }
    let (mut effort, mut thinking, mut fast, mut one_million) = (None, None, false, false);
    for (key, order, name) in &family.entries {
        match slug(key, ' ').as_str() {
            "fast mode" => fast = *order == 1,
            "thinking" => thinking = Some(*order == 1),
            "1m context" => one_million = *order == 1,
            "effort" | "reasoning effort" => effort = family_effort(name),
            _ => {}
        }
    }
    // Claude pairs share one "High" label; the Thinking axis decides the route.
    if thinking == Some(false) {
        effort = Some("off");
    }
    let base = slug(label, '-');
    if base.is_empty() {
        return;
    }
    let (context_suffix, fast_suffix) = (
        if one_million { "1m" } else { "" },
        if fast { "fast" } else { "" },
    );
    let id = [base.as_str(), context_suffix, fast_suffix]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let position = lanes.iter().position(|lane| lane.id == id).unwrap_or_else(|| {
        lanes.push(FamilyLane {
            name: format!(
                "{label}{}{}",
                if one_million { " 1M" } else { "" },
                if fast { " Fast" } else { "" }
            ),
            id,
            members: Vec::new(),
            default_member: None,
            routing: BTreeMap::new(),
        });
        lanes.len() - 1
    });
    let lane = &mut lanes[position];
    lane.members.push(uid.to_owned());
    if lane.default_member.is_none() && (config.is_default_in_family || family.is_default) {
        lane.default_member = Some(uid.to_owned());
    }
    if let Some(effort) = effort {
        lane.routing.entry(effort).or_insert_with(|| uid.to_owned());
    }
}

/// Collapse the lanes that declare an effort ladder into one logical model; a
/// lane with nothing to route leaves its members standalone.
fn collapse_family_lanes(
    entries: &mut Vec<DevinCatalogEntry>,
    lanes: Vec<FamilyLane>,
    account_default: &str,
) {
    for lane in lanes {
        let mut effort_routes = FAMILY_EFFORTS
            .iter()
            .filter_map(|effort| {
                lane.routing
                    .get(effort)
                    .map(|uid| ((*effort).to_owned(), uid.clone()))
            })
            .collect::<Vec<_>>();
        if effort_routes.is_empty() {
            continue;
        }
        if let Some(off) = lane.routing.get("off") {
            effort_routes.insert(0, ("off".to_owned(), off.clone()));
        }
        let head = lane
            .default_member
            .as_ref()
            .or_else(|| lane.members.first())
            .cloned()
            .unwrap_or_default();
        let Some(mut family) = entries.iter().find(|entry| entry.id == head).cloned() else {
            continue;
        };
        family.default = entries
            .iter()
            .any(|entry| entry.default && lane.members.contains(&entry.id));
        // The account default outranks the family's own lane when an effort
        // routes to it; a no-thinking default keeps the family's lane.
        let account_routed = effort_routes
            .iter()
            .any(|(effort, uid)| effort != "off" && uid == account_default);
        family.request_model = Some(if account_routed {
            account_default.to_owned()
        } else {
            head
        });
        family.id = lane.id;
        family.name = lane.name;
        family.effort_routes = effort_routes;
        entries.retain(|entry| entry.id != family.id && !lane.members.contains(&entry.id));
        entries.push(family);
    }
}

fn config_context_window(config: &ClientModelConfig) -> u64 {
    if config.max_tokens > 0 {
        config.max_tokens as u64
    } else if config.info_max_tokens > 0 {
        config.info_max_tokens as u64
    } else {
        200_000
    }
}

fn config_max_output_tokens(config: &ClientModelConfig) -> u32 {
    u32::try_from(config.info_max_output_tokens)
        .ok()
        .filter(|tokens| *tokens > 0)
        .unwrap_or(64_000)
}

fn config_accepts_images(config: &ClientModelConfig, uid: &str) -> bool {
    config.feature_images.unwrap_or(config.supports_images)
        && !matches!(uid, "swe-1-6" | "swe-1-6-fast")
}

/// Decode a `GetCliModelConfigsResponse`: `client_model_configs = 1`,
/// `default_override_model_config = 3 { model_uid = 3 }`.
fn normalize_model_configs(payload: &[u8]) -> Vec<DevinCatalogEntry> {
    let mut default_uid = String::new();
    let mut configs = Vec::new();
    for field in ProtoCursor::new(payload).fields() {
        match field.number {
            1 => configs.push(decode_client_model_config(field.bytes)),
            3 => {
                for nested in ProtoCursor::new(field.bytes).fields() {
                    if nested.number == 3 {
                        nested.string().trim().clone_into(&mut default_uid);
                    }
                }
            }
            _ => {}
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    let mut lanes = Vec::new();
    for config in &configs {
        let uid = config.model_uid.trim();
        if config.disabled
            || is_internal_display(config.info_display_option)
            || uid.is_empty()
            || is_fusion_devin_model_id(uid)
            || !seen.insert(uid.to_owned())
        {
            continue;
        }
        let is_router =
            config.info_display_option == DISPLAY_OPTION_MODEL_ROUTER || config.info_is_model_router;
        entries.push(DevinCatalogEntry {
            id: uid.to_owned(),
            name: if config.label.trim().is_empty() {
                uid.to_owned()
            } else {
                config.label.trim().to_owned()
            },
            context_window: config_context_window(config),
            max_output_tokens: config_max_output_tokens(config),
            accepts_images: config_accepts_images(config, uid),
            model_router: is_router && !config.info_has_harness_uids,
            default: uid == default_uid,
            request_model: None,
            effort_routes: Vec::new(),
            parallel_tool_calls: config.feature_parallel_tools,
        });
        // A router is a dispatcher, not an effort tier, even when filed under a family.
        if !is_router {
            collect_family_lane(&mut lanes, config, uid);
        }
    }
    collapse_family_lanes(&mut entries, lanes, &default_uid);
    entries.sort_by(|left, right| left.id.cmp(&right.id));
    entries
}

/// Fetch the account catalog through `GetCliModelConfigs` and normalize it.
/// Returns `Err` on transport/decode failure; callers fall back to the seed
/// table or the cached snapshot.
pub async fn fetch_devin_model_configs(
    client: &reqwest::Client,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<DevinCatalogEntry>, ProviderError> {
    let url = format!(
        "{}{}",
        base_url.trim_end_matches('/'),
        DEVIN_MODEL_CONFIGS_PATH
    );
    let mut body = Vec::with_capacity(192);
    proto_len_field(&mut body, 1, &encode_discovery_metadata(api_key));
    let response = client
        .post(&url)
        .header("content-type", "application/proto")
        .header("connect-protocol-version", "1")
        .header("accept", "*/*")
        .timeout(Duration::from_secs(15))
        .body(body)
        .send()
        .await
        .map_err(|error| ProviderError::Transport {
            safe_to_retry: error.is_connect() || error.is_timeout(),
            message: format!(
                "Devin catalog connection: {}",
                redact_values(&error.without_url().to_string(), &[api_key.to_owned()])
            ),
        })?;
    if !response.status().is_success() {
        return Err(ProviderError::Remote {
            message: format!("Devin catalog failed ({})", response.status().as_u16()),
        });
    }
    let payload = response
        .bytes()
        .await
        .map_err(|error| ProviderError::Transport {
            safe_to_retry: false,
            message: format!(
                "Devin catalog body: {}",
                redact_values(&error.without_url().to_string(), &[api_key.to_owned()])
            ),
        })?;
    if payload.len() > MAX_MODEL_CONFIGS_BYTES {
        return Err(ProviderError::InvalidResponse {
            message: "Devin catalog exceeds its bound".into(),
        });
    }
    let entries = normalize_model_configs(&payload);
    if entries.is_empty() {
        // The backend gates the catalog on the pinned client identity; an
        // empty 200 is the failure signature of a stale pin.
        return Err(ProviderError::InvalidResponse {
            message: "Devin catalog returned no usable models".into(),
        });
    }
    Ok(entries)
}

// ---------- response decoding ----------

#[derive(Default)]
struct ChatDelta {
    delta_text: String,
    delta_thinking: String,
    delta_signature: String,
    stop_reason: u64,
    tool_calls: Vec<(String, String, String)>, // id, name, arguments_json
    input_tokens: u64,
    output_tokens: u64,
    cache_write_tokens: u64,
    cache_read_tokens: u64,
    has_usage: bool,
}

fn decode_chat_delta(bytes: &[u8]) -> ChatDelta {
    let mut delta = ChatDelta::default();
    let mut cursor = ProtoCursor::new(bytes);
    while let Some(Some(field)) = cursor.next() {
        match field.number {
            3 => field.string().clone_into(&mut delta.delta_text),
            5 => delta.stop_reason = field.varint,
            6 => {
                // ChatToolCall { id=1, name=2, arguments_json=3 }
                let mut id = String::new();
                let mut name = String::new();
                let mut args = String::new();
                let mut call_cursor = ProtoCursor::new(field.bytes);
                while let Some(Some(call)) = call_cursor.next() {
                    match call.number {
                        1 => call.string().clone_into(&mut id),
                        2 => call.string().clone_into(&mut name),
                        3 => call.string().clone_into(&mut args),
                        _ => {}
                    }
                }
                delta.tool_calls.push((id, name, args));
            }
            7 => {
                // ModelUsageStats { input=2, output=3, cache_write=4, cache_read=5 }
                let mut usage_cursor = ProtoCursor::new(field.bytes);
                while let Some(Some(usage)) = usage_cursor.next() {
                    match usage.number {
                        2 => delta.input_tokens = usage.varint,
                        3 => delta.output_tokens = usage.varint,
                        4 => delta.cache_write_tokens = usage.varint,
                        5 => delta.cache_read_tokens = usage.varint,
                        _ => {}
                    }
                }
                delta.has_usage = true;
            }
            9 => field.string().clone_into(&mut delta.delta_thinking),
            10 => field.string().clone_into(&mut delta.delta_signature),
            _ => {}
        }
    }
    delta
}

#[derive(Default)]
struct UserJwt {
    user_jwt: String,
    custom_api_server_url: String,
}

fn decode_get_user_jwt(bytes: &[u8]) -> Option<UserJwt> {
    let mut response = UserJwt::default();
    let mut cursor = ProtoCursor::new(bytes);
    while let Some(Some(field)) = cursor.next() {
        match field.number {
            1 => field.string().clone_into(&mut response.user_jwt),
            2 => field.string().clone_into(&mut response.custom_api_server_url),
            _ => {}
        }
    }
    (!response.user_jwt.is_empty()).then_some(response)
}

#[derive(Default)]
struct ModelAssignment {
    assignment_jwt: String,
    model_uid: String,
}

fn decode_assign_model(bytes: &[u8]) -> Option<ModelAssignment> {
    let mut cursor = ProtoCursor::new(bytes);
    while let Some(Some(field)) = cursor.next() {
        if field.number != 1 {
            continue;
        }
        let mut assignment = ModelAssignment::default();
        let mut nested_cursor = ProtoCursor::new(field.bytes);
        while let Some(Some(nested)) = nested_cursor.next() {
            match nested.number {
                1 => nested.string().clone_into(&mut assignment.assignment_jwt),
                2 => nested.string().clone_into(&mut assignment.model_uid),
                _ => {}
            }
        }
        if !assignment.assignment_jwt.is_empty() && !assignment.model_uid.is_empty() {
            return Some(assignment);
        }
    }
    None
}

/// Decode a unary response that may arrive as a bare protobuf or wrapped in a
/// Connect envelope (edges differ). Bare decode is tried first.
fn decode_unary<T>(
    payload: &[u8],
    decode: impl Fn(&[u8]) -> Option<T>,
) -> Option<T> {
    if let Some(decoded) = decode(payload) {
        return Some(decoded);
    }
    // Connect envelope: skip the 5-byte header when it matches the payload
    // length exactly (unary responses are a single frame).
    if payload.len() >= 5 {
        let length = u32::from_be_bytes(payload[1..5].try_into().ok()?) as usize;
        if length == payload.len() - 5 {
            return decode(&payload[5..]);
        }
    }
    None
}

// ---------- stream state ----------

#[derive(Default)]
struct DevinStreamState {
    reasoning_open: bool,
    /// Accumulated `arguments_json` per tool-call id, so cumulative and
    /// chunked argument streams both finish with the full payload.
    tool_args: BTreeMap<String, String>,
    tool_names: BTreeMap<String, String>,
    /// Stable 0-based slot index per tool-call id so parallel tool calls emit
    /// distinct `ToolCallDelta { index: Some(slot), .. }` indices for streaming
    /// speculation and normalization.
    tool_indices: HashMap<String, u32>,
    last_tool_id: Option<String>,
    stop_reason: u64,
    saw_trailer: bool,
    /// Cumulative usage totals already emitted as additive partials.
    input_tokens_reported: u64,
    output_tokens_reported: u64,
    input_complete_reported: bool,
    usage: UsageBreakdown,
    has_usage: bool,
    /// Latest `delta_signature`; replayed with the thinking on the next turn.
    signature: String,
    saw_output: bool,
}

// ---------- adapter ----------

pub struct DevinAdapter {
    endpoint: String,
    model_id: String,
    api_key: String,
    cascade_id: String,
    max_output_tokens: u32,
    system_prompt: Option<String>,
    response_cache_scope_id: Option<u64>,
    model_router: bool,
    reasoning_effort: Option<String>,
    /// Final `chat_model_uid` (or router uid); `model_id` is the logical model.
    chat_model_uid: String,
    parallel_tool_calls: bool,
    accepts_images: bool,
    /// See [`compactable_history_bytes`]; recorded per prepared request.
    history_bytes: AtomicUsize,
    next_pending_id: AtomicU64,
    /// In-flight prepared bodies keyed by `connect_request_id` so concurrent
    /// subagents or speculative compactions sharing an adapter never collide.
    pending: Mutex<HashMap<u64, PendingChatBody>>,
    /// Per-stream `history_bytes` captured by `connect_preflight` for `new_connect_parser`.
    stream_history_bytes: Mutex<HashMap<u64, usize>>,
    stream: Mutex<DevinStreamState>,
    /// Router assignments reused across the turns of a run; shared with the
    /// stream parsers so a rejected stream drops them.
    assignments: Arc<AssignmentMemo>,
    /// The tool list and its encodings, reused while the tools stay the same
    /// and shared across forked subagent conversations.
    tools_memo: Arc<Mutex<ToolsMemo>>,
    /// Incremental protobuf cache for the append-only message prefix.
    prompt_prefix_cache: Mutex<PromptPrefixCache>,
}

struct CachedEncodedMessage {
    msg_fp: u64,
    /// Full encoded field 3 (`key + len + payload`) or empty when skipped.
    encoded_field: Vec<u8>,
    /// Inner `ChatMessagePrompt` payload length (matches `compactable_history_bytes`).
    raw_len: usize,
    /// Component accounting bucket: 0 = system/developer, 1 = tool, 2 = history.
    bucket: u8,
    /// Whether this message emitted a prompt entry (used for `active_tail` accounting).
    emitted: bool,
    /// Deterministic SHA-256 of the message's semantic fields (without `cascade_id`).
    content_sha256: [u8; 32],
}

#[derive(Default)]
struct PromptPrefixCache {
    cascade_id: String,
    entries: Vec<Arc<CachedEncodedMessage>>,
}

fn sha256_len_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn sha256_json_value(hasher: &mut Sha256, value: &Value) {
    match value {
        Value::Null => hasher.update([0u8]),
        Value::Bool(b) => hasher.update([1u8, u8::from(*b)]),
        Value::Number(n) => {
            hasher.update([2u8]);
            if let Some(u) = n.as_u64() {
                hasher.update([0u8]);
                hasher.update(u.to_le_bytes());
            } else if let Some(i) = n.as_i64() {
                hasher.update([1u8]);
                hasher.update(i.to_le_bytes());
            } else if let Some(f) = n.as_f64() {
                hasher.update([2u8]);
                hasher.update(f.to_bits().to_le_bytes());
            }
        }
        Value::String(s) => {
            hasher.update([3u8]);
            sha256_len_bytes(hasher, s.as_bytes());
        }
        Value::Array(items) => {
            hasher.update([4u8]);
            hasher.update((items.len() as u64).to_le_bytes());
            for item in items {
                sha256_json_value(hasher, item);
            }
        }
        Value::Object(map) => {
            hasher.update([5u8]);
            hasher.update((map.len() as u64).to_le_bytes());
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for key in keys {
                sha256_len_bytes(hasher, key.as_bytes());
                if let Some(val) = map.get(key) {
                    sha256_json_value(hasher, val);
                }
            }
        }
    }
}

fn message_content_sha256(adapter: &DevinAdapter, message: &ProviderMessage) -> [u8; 32] {
    let mut hasher = Sha256::new();
    sha256_len_bytes(&mut hasher, message.role.as_bytes());
    sha256_len_bytes(&mut hasher, message.content.as_bytes());
    sha256_len_bytes(
        &mut hasher,
        message.name.as_deref().unwrap_or("").as_bytes(),
    );
    sha256_len_bytes(
        &mut hasher,
        message.tool_call_id.as_deref().unwrap_or("").as_bytes(),
    );
    hasher.update((message.content_blocks.len() as u64).to_le_bytes());
    for block in &message.content_blocks {
        match block {
            super::ProviderContentBlock::Text(t) => {
                hasher.update([1u8]);
                sha256_len_bytes(&mut hasher, t.as_bytes());
            }
            super::ProviderContentBlock::Image { media_type, data } => {
                hasher.update([2u8]);
                sha256_len_bytes(&mut hasher, media_type.as_bytes());
                sha256_len_bytes(&mut hasher, data.as_bytes());
            }
            super::ProviderContentBlock::Audio { media_type, data } => {
                hasher.update([3u8]);
                sha256_len_bytes(&mut hasher, media_type.as_bytes());
                sha256_len_bytes(&mut hasher, data.as_bytes());
            }
            super::ProviderContentBlock::File { media_type, data } => {
                hasher.update([4u8]);
                sha256_len_bytes(&mut hasher, media_type.as_bytes());
                sha256_len_bytes(&mut hasher, data.as_bytes());
            }
            super::ProviderContentBlock::Unsupported { kind } => {
                hasher.update([5u8]);
                sha256_len_bytes(&mut hasher, kind.as_bytes());
            }
        }
    }
    hasher.update((message.tool_calls.len() as u64).to_le_bytes());
    for call in &message.tool_calls {
        sha256_len_bytes(&mut hasher, call.id.as_bytes());
        sha256_len_bytes(&mut hasher, call.name.as_bytes());
        sha256_len_bytes(&mut hasher, call.arguments.as_bytes());
    }
    if let Some(reasoning) = message
        .chat_reasoning
        .as_ref()
        .filter(|state| state.belongs_to(adapter))
    {
        hasher.update([1u8]);
        sha256_len_bytes(&mut hasher, reasoning.content.as_bytes());
        let sig = reasoning
            .details
            .first()
            .and_then(|d| d.get("signature"))
            .and_then(Value::as_str)
            .unwrap_or("");
        sha256_len_bytes(&mut hasher, sig.as_bytes());
    } else {
        hasher.update([0u8]);
    }
    hasher.finalize().into()
}

fn hash_json_value(hasher: &mut impl std::hash::Hasher, value: &Value) {
    use std::hash::Hash;
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(b) => {
            1u8.hash(hasher);
            b.hash(hasher);
        }
        Value::Number(n) => {
            2u8.hash(hasher);
            if let Some(u) = n.as_u64() {
                0u8.hash(hasher);
                u.hash(hasher);
            } else if let Some(i) = n.as_i64() {
                1u8.hash(hasher);
                i.hash(hasher);
            } else if let Some(f) = n.as_f64() {
                2u8.hash(hasher);
                f.to_bits().hash(hasher);
            }
        }
        Value::String(s) => {
            3u8.hash(hasher);
            s.len().hash(hasher);
            hasher.write(s.as_bytes());
        }
        Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_json_value(hasher, item);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            for (k, v) in map {
                k.len().hash(hasher);
                hasher.write(k.as_bytes());
                hash_json_value(hasher, v);
            }
        }
    }
}

/// Fast direct structural hash of the tools' JSON without string serialization.
fn tools_fingerprint(tools: &[Value]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write_usize(tools.len());
    for tool in tools {
        hash_json_value(&mut hasher, tool);
    }
    hasher.finish()
}

fn message_prefix_fingerprint(adapter: &DevinAdapter, index: usize, message: &ProviderMessage) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    index.hash(&mut h);
    message.role.hash(&mut h);
    message.content.hash(&mut h);
    message.tool_call_id.hash(&mut h);
    message.content_blocks.len().hash(&mut h);
    for block in &message.content_blocks {
        match block {
            super::ProviderContentBlock::Text(t) => {
                1u8.hash(&mut h);
                t.hash(&mut h);
            }
            super::ProviderContentBlock::Image { media_type, data } => {
                2u8.hash(&mut h);
                media_type.hash(&mut h);
                data.len().hash(&mut h);
                h.write(data.as_bytes());
            }
            _ => 3u8.hash(&mut h),
        }
    }
    message.tool_calls.len().hash(&mut h);
    for call in &message.tool_calls {
        call.id.hash(&mut h);
        call.name.hash(&mut h);
        call.arguments.hash(&mut h);
    }
    if let Some(reasoning) = message
        .chat_reasoning
        .as_ref()
        .filter(|state| state.belongs_to(adapter))
    {
        1u8.hash(&mut h);
        reasoning.content.hash(&mut h);
        if let Some(sig) = reasoning
            .details
            .first()
            .and_then(|d| d.get("signature"))
            .and_then(Value::as_str)
        {
            sig.hash(&mut h);
        }
    } else {
        0u8.hash(&mut h);
    }
    h.finish()
}

fn encode_single_message_for_cache(
    adapter: &DevinAdapter,
    index: usize,
    message: &ProviderMessage,
    msg_fp: u64,
) -> CachedEncodedMessage {
    let cascade_id = adapter.cascade_id.as_str();
    let parts = match message.role.as_str() {
        "user" | "system" | "developer" => {
            let (mut prompt, images) = message_text_and_images(message);
            if index == 0 && message.role == "user" {
                if let Some((snapshot, user_and_dynamic)) =
                    super::split_shared_workspace_snapshot(&prompt)
                {
                    prompt = format!("{snapshot}\n\n{user_and_dynamic}");
                }
            }
            Some(ChatPromptParts {
                message_id: deterministic_uuid(&format!("{cascade_id}\0{index}\0{}", message.role)),
                source: CHAT_SOURCE_USER,
                prompt,
                thinking: String::new(),
                signature: String::new(),
                signature_type: String::new(),
                tool_calls: Vec::new(),
                tool_call_id: String::new(),
                tool_result_is_error: false,
                images,
            })
        }
        "assistant" => {
            let tool_calls = message
                .tool_calls
                .iter()
                .map(|call| encode_tool_call(&wire_tool_call_id(&call.id), &call.name, &call.arguments))
                .collect::<Vec<_>>();
            let reasoning = message
                .chat_reasoning
                .as_ref()
                .filter(|state| state.belongs_to(adapter));
            let thinking = reasoning.map(|state| state.content.clone()).unwrap_or_default();
            let signature = reasoning
                .and_then(|state| state.details.first())
                .and_then(|detail| detail.get("signature"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if message.content.is_empty()
                && thinking.is_empty()
                && signature.is_empty()
                && tool_calls.is_empty()
            {
                None
            } else {
                Some(ChatPromptParts {
                    message_id: deterministic_uuid(&format!("{cascade_id}\0{index}\0assistant")),
                    source: CHAT_SOURCE_SYSTEM,
                    prompt: message.content.clone(),
                    thinking,
                    signature,
                    signature_type: String::new(),
                    tool_calls,
                    tool_call_id: String::new(),
                    tool_result_is_error: false,
                    images: Vec::new(),
                })
            }
        }
        "tool" => {
            let tool_call_id = wire_tool_call_id(message.tool_call_id.as_deref().unwrap_or_default());
            let (prompt, images) = message_text_and_images(message);
            Some(ChatPromptParts {
                message_id: deterministic_uuid(&format!(
                    "{cascade_id}\0{index}\0tool\0{tool_call_id}"
                )),
                source: CHAT_SOURCE_TOOL,
                prompt,
                thinking: String::new(),
                signature: String::new(),
                signature_type: String::new(),
                tool_calls: Vec::new(),
                tool_call_id,
                tool_result_is_error: false,
                images,
            })
        }
        _ => None,
    };
    let bucket = match message.role.as_str() {
        "system" | "developer" => 0,
        "tool" => 1,
        _ => 2,
    };
    let content_sha256 = message_content_sha256(adapter, message);
    match parts {
        Some(parts) => {
            let payload = encode_chat_message_prompt(&parts);
            let raw_len = payload.len();
            let mut encoded_field = Vec::with_capacity(raw_len + 8);
            proto_len_field(&mut encoded_field, 3, &payload);
            CachedEncodedMessage {
                msg_fp,
                encoded_field,
                raw_len,
                bucket,
                emitted: true,
                content_sha256,
            }
        }
        None => CachedEncodedMessage {
            msg_fp,
            encoded_field: Vec::new(),
            raw_len: 0,
            bucket,
            emitted: false,
            content_sha256,
        },
    }
}

/// Most `(tools, chat_model_uid)` encodings kept; a router can alternate uids.
const TOOLS_MEMO_ENCODINGS: usize = 8;

/// The last tool list a request carried (shared, not cloned per turn) and the
/// `ChatToolDefinition` bytes per `(tools fingerprint, chat_model_uid)`.
#[derive(Default)]
struct ToolsMemo {
    tools: Option<(u64, Arc<[Value]>, u64, [u8; 32])>,
    encoded: HashMap<(u64, String), Arc<Vec<u8>>>,
}

/// `GetChatMessageRequest` in its Connect envelope, written in one buffer: the
/// 5 header bytes are reserved up front and the length filled in at the end.
/// Auth fields come first (metadata 1, chat_model_uid 21, assignment jwt 26),
/// then the pending body and the tool definitions.
fn frame_chat_message(
    metadata: &[u8],
    chat_model_uid: &str,
    assignment_jwt: &str,
    pending_body: &[u8],
    tools: &[u8],
) -> Vec<u8> {
    let mut framed =
        Vec::with_capacity(5 + metadata.len() + pending_body.len() + tools.len() + 512);
    // 1 flag byte (0x00 uncompressed) + u32be length, like the omp
    // `frameConnectMessage` writer.
    framed.extend_from_slice(&[0; 5]);
    proto_len_field(&mut framed, 1, metadata);
    proto_string_field(&mut framed, 21, chat_model_uid);
    if !assignment_jwt.is_empty() {
        proto_string_field(&mut framed, 26, assignment_jwt);
    }
    framed.extend_from_slice(pending_body);
    framed.extend_from_slice(tools);
    let len = (framed.len() - 5) as u32;
    framed[1..5].copy_from_slice(&len.to_be_bytes());
    framed
}

impl DevinAdapter {
    pub fn new(
        endpoint: &str,
        model: &str,
        api_key: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<Self, ProviderError> {
        if !is_devin_model_id(model) {
            return Err(ProviderError::InvalidResponse {
                message: format!("unsupported Devin model: {model}"),
            });
        }
        let model_spec = devin_model(model);
        let model_router =
            model_spec.is_some_and(|model| model.model_router) || is_devin_router_model(model);
        let accepts_images = !model_router && model_spec.is_some_and(|model| model.accepts_images);
        Ok(Self {
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            model_id: model.to_owned(),
            api_key: api_key.to_owned(),
            cascade_id: random_uuid(),
            max_output_tokens: model_spec
                .map_or(super::DEFAULT_MAX_OUTPUT_TOKENS, |model| {
                    model.max_output_tokens
                }),
            system_prompt: None,
            response_cache_scope_id: Some(super::next_response_cache_scope_id()),
            model_router,
            reasoning_effort: reasoning_effort.map(str::to_owned),
            chat_model_uid: model.to_owned(),
            parallel_tool_calls: false,
            accepts_images,
            history_bytes: AtomicUsize::new(0),
            next_pending_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            stream_history_bytes: Mutex::new(HashMap::new()),
            stream: Mutex::new(DevinStreamState::default()),
            assignments: global_assignments(),
            tools_memo: Arc::new(Mutex::new(ToolsMemo::default())),
            prompt_prefix_cache: Mutex::new(PromptPrefixCache::default()),
        })
    }

    pub fn with_max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = tokens.max(1);
        self
    }

    /// Applies what discovery knows about this model: its wire uid at the
    /// session's effort, router status and parallel-tool support.
    pub fn with_catalog_entry(mut self, entry: &DevinCatalogEntry) -> Result<Self, ProviderError> {
        if let Some(effort) = self.reasoning_effort.as_deref() {
            if !entry.effort_routes.is_empty()
                && !entry.effort_routes.iter().any(|(route, _)| route == effort)
            {
                return Err(ProviderError::InvalidResponse {
                    message: format!(
                        "unsupported reasoning effort for Devin model {}: {effort}",
                        entry.id
                    ),
                });
            }
        }
        self.chat_model_uid = entry
            .chat_model_uid(self.reasoning_effort.as_deref())
            .to_owned();
        self.model_router = entry.model_router;
        self.parallel_tool_calls = entry.parallel_tool_calls;
        self.accepts_images = !entry.model_router && entry.accepts_images;
        Ok(self)
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Threads the session's turns on the server: `cascade_id` is its id.
    pub fn with_session_id(mut self, id: impl Into<String>) -> Self {
        let id = id.into();
        if !id.trim().is_empty() {
            self.cascade_id = id;
        }
        self
    }

    pub fn with_response_cache_scope_id(mut self, id: u64) -> Self {
        self.response_cache_scope_id = Some(id);
        self
    }

    fn lock_stream(&self) -> std::sync::MutexGuard<'_, DevinStreamState> {
        self.stream.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Build the pending chat body for `messages` + `tools` using the
    /// incremental protobuf prefix cache (single pass for bytes + history_bytes).
    fn build_pending(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
        system_prompt_override: Option<&str>,
        include_prompt_cache: bool,
    ) -> PendingChatBody {
        let system_prompt = system_prompt_override
            .or(self.system_prompt.as_deref())
            .unwrap_or_default();
        let active_tail = match messages.last().map(|message| message.role.as_str()) {
            Some("user") => 1,
            Some("developer") => messages
                .iter()
                .rev()
                .take_while(|message| matches!(message.role.as_str(), "user" | "developer"))
                .count(),
            _ => 0,
        };

        let fps: Vec<u64> = messages
            .iter()
            .enumerate()
            .map(|(index, message)| message_prefix_fingerprint(self, index, message))
            .collect();
        let snapshot: Vec<Arc<CachedEncodedMessage>> = {
            let (hit, common) = {
                let mut cache = self
                    .prompt_prefix_cache
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if cache.cascade_id != self.cascade_id {
                    cache.cascade_id.clone_from(&self.cascade_id);
                    cache.entries.clear();
                }
                let common = cache
                    .entries
                    .iter()
                    .zip(fps.iter())
                    .take_while(|(entry, fp)| entry.msg_fp == **fp)
                    .count();
                if common == messages.len() {
                    cache.entries.truncate(common);
                    (Some(cache.entries.clone()), common)
                } else {
                    (None, common)
                }
            };
            if let Some(entries) = hit {
                entries
            } else {
                let built: Vec<Arc<CachedEncodedMessage>> = (common..messages.len())
                    .map(|idx| {
                        Arc::new(encode_single_message_for_cache(
                            self,
                            idx,
                            &messages[idx],
                            fps[idx],
                        ))
                    })
                    .collect();
                let mut cache = self
                    .prompt_prefix_cache
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if cache.cascade_id != self.cascade_id {
                    cache.cascade_id.clone_from(&self.cascade_id);
                    cache.entries.clear();
                }
                let now_common = cache
                    .entries
                    .iter()
                    .zip(fps.iter())
                    .take_while(|(entry, fp)| entry.msg_fp == **fp)
                    .count();
                cache.entries.truncate(now_common);
                if now_common >= common {
                    let skip = now_common - common;
                    if skip <= built.len() {
                        cache.entries.extend(built.into_iter().skip(skip));
                    }
                } else {
                    for idx in now_common..common {
                        cache.entries.push(Arc::new(encode_single_message_for_cache(
                            self,
                            idx,
                            &messages[idx],
                            fps[idx],
                        )));
                    }
                    cache.entries.extend(built);
                }
                cache.entries.clone()
            }
        };

        let (mut body, history_bytes, mut components, input_item_hashes, messages_sha256) = {
            let total_emitted = snapshot.iter().filter(|e| e.emitted).count();
            let compactable_emitted = total_emitted.saturating_sub(active_tail);
            let total_encoded_bytes: usize = snapshot.iter().map(|e| e.encoded_field.len()).sum();
            let mut body = Vec::with_capacity(system_prompt.len() + total_encoded_bytes + 512);
            proto_string_field(&mut body, 2, system_prompt);
            let mut history_bytes = 0usize;
            let mut seen_emitted = 0usize;
            let mut components = super::ProviderRequestComponents {
                system_bytes: system_prompt.len() as u64,
                tool_schema_bytes: 0,
                history_bytes: 0,
                tool_result_bytes: 0,
            };
            let mut input_item_hashes = Vec::with_capacity(snapshot.len());
            let mut messages_hasher = Sha256::new();
            messages_hasher.update((snapshot.len() as u64).to_le_bytes());
            for entry in &snapshot {
                messages_hasher.update(entry.content_sha256);
                input_item_hashes.push(entry.msg_fp);
                let accounted = entry.raw_len as u64;
                match entry.bucket {
                    0 => components.system_bytes = components.system_bytes.saturating_add(accounted),
                    1 => {
                        components.tool_result_bytes =
                            components.tool_result_bytes.saturating_add(accounted);
                    }
                    _ => components.history_bytes = components.history_bytes.saturating_add(accounted),
                }
                if entry.emitted {
                    body.extend_from_slice(&entry.encoded_field);
                    if seen_emitted < compactable_emitted {
                        history_bytes = history_bytes.saturating_add(entry.raw_len);
                    }
                    seen_emitted += 1;
                }
            }
            let messages_sha256: [u8; 32] = messages_hasher.finalize().into();
            (body, history_bytes, components, input_item_hashes, messages_sha256)
        };
        self.history_bytes.store(history_bytes, Ordering::Relaxed);
        proto_varint_field(&mut body, 7, REQUEST_TYPE_CASCADE);
        proto_message_field(&mut body, 8, encode_completion_configuration(self.max_output_tokens.into()));
        proto_bool_field(&mut body, 11, !self.parallel_tool_calls);
        proto_message_field(&mut body, 12, encode_tool_choice_auto());
        if include_prompt_cache {
            proto_message_field(&mut body, 13, encode_prompt_cache_options());
        }
        proto_string_field(&mut body, 16, &self.cascade_id);
        proto_varint_field(&mut body, 20, PLANNER_MODE_DEFAULT);
        proto_string_field(&mut body, 22, &random_uuid());

        let (shared_tools, tools_fp, tool_schema_bytes, tools_sha256) = self.shared_tools(tools);
        components.tool_schema_bytes = tool_schema_bytes;
        let stable_prefixes = super::ProviderRequestFingerprints {
            system: super::fnv1a64(system_prompt.as_bytes()),
            tools: tools_fp,
        };
        let system_sha256: [u8; 32] = {
            let mut sh = Sha256::new();
            sha256_len_bytes(&mut sh, system_prompt.as_bytes());
            sh.finalize().into()
        };
        let digest_ctx = DevinBodyDigestContext {
            system_sha256,
            tools_sha256,
            messages_sha256,
            max_output_tokens: self.max_output_tokens,
            parallel_tool_calls: self.parallel_tool_calls,
            include_prompt_cache,
        };
        let body_digest = compute_devin_body_digest(
            &digest_ctx,
            &self.chat_model_uid,
            self.reasoning_effort.as_deref(),
        );
        let router_prompt = if self.model_router {
            // The router scores the current user turn on its own; prefer the
            // actual user message so synthetic runtime `developer` reminders
            // mid-tool-loop do not invalidate AssignmentMemo and force an
            // extra AssignModel RTT.
            messages
                .iter()
                .rev()
                .find(|message| message.role == "user")
                .or_else(|| {
                    messages
                        .iter()
                        .rev()
                        .find(|message| message.role == "developer")
                })
                .map(|message| {
                    let (prompt, images) = message_text_and_images(message);
                    encode_chat_message_prompt(&ChatPromptParts {
                        message_id: String::new(),
                        source: CHAT_SOURCE_USER,
                        prompt,
                        thinking: String::new(),
                        signature: String::new(),
                        signature_type: String::new(),
                        tool_calls: Vec::new(),
                        tool_call_id: String::new(),
                        tool_result_is_error: false,
                        images,
                    })
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        PendingChatBody {
            body,
            chat_model_uid: self.chat_model_uid.clone(),
            use_model_router: self.model_router,
            router_prompt,
            cascade_id: self.cascade_id.clone(),
            tools: shared_tools,
            tools_fp,
            history_bytes,
            components,
            stable_prefixes,
            input_item_hashes,
            body_digest,
            digest_ctx,
        }
    }

    /// The request's tool list, shared with the previous request while the
    /// tools are unchanged instead of cloned every turn.
    fn shared_tools(&self, tools: &[Value]) -> (Arc<[Value]>, u64, u64, [u8; 32]) {
        let fp = tools_fingerprint(tools);
        let mut memo = self
            .tools_memo
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((cached_fp, cached, schema_bytes, tools_sha256)) = &memo.tools {
            if *cached_fp == fp && cached.as_ref() == tools {
                return (Arc::clone(cached), fp, *schema_bytes, *tools_sha256);
            }
        }
        let schema_bytes = tools
            .iter()
            .map(super::provider_serialized_value_bytes)
            .fold(0u64, u64::saturating_add);
        let mut tools_hasher = Sha256::new();
        tools_hasher.update((tools.len() as u64).to_le_bytes());
        for tool in tools {
            sha256_json_value(&mut tools_hasher, tool);
        }
        let tools_sha256: [u8; 32] = tools_hasher.finalize().into();
        let shared: Arc<[Value]> = Arc::from(tools.to_vec());
        memo.tools = Some((fp, Arc::clone(&shared), schema_bytes, tools_sha256));
        (shared, fp, schema_bytes, tools_sha256)
    }

    /// [`Self::encode_tools`] memoized by `(tools fingerprint, chat_model_uid)`.
    fn encoded_tools(&self, tools: &[Value], tools_fp: u64, chat_model_uid: &str) -> Arc<Vec<u8>> {
        let key = (tools_fp, chat_model_uid.to_owned());
        if let Some(encoded) = self
            .tools_memo
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .encoded
            .get(&key)
        {
            return Arc::clone(encoded);
        }
        let encoded = Arc::new(self.encode_tools(tools, chat_model_uid));
        let mut memo = self
            .tools_memo
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if memo.encoded.len() >= TOOLS_MEMO_ENCODINGS {
            memo.encoded.clear();
        }
        memo.encoded.insert(key, Arc::clone(&encoded));
        encoded
    }

    /// `ChatToolDefinition`s for the final uid, as repeated field 10.
    fn encode_tools(&self, tools: &[Value], chat_model_uid: &str) -> Vec<u8> {
        let gemini = is_gemini_uid(&self.model_id) || is_gemini_uid(chat_model_uid);
        let claude = [self.model_id.as_str(), chat_model_uid].iter().any(|uid| uid.to_ascii_lowercase().contains("claude"));
        let mut out = Vec::new();
        for tool in tools {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut schema = tool
                .get("input_schema")
                .or_else(|| tool.get("parameters"))
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            if gemini {
                scalarize_schema_types(&mut schema);
            }
            // Claude behind Cascade: the Messages API refuses top-level combinators.
            if claude {
                super::strip_top_level_combinators(&mut schema);
            }
            proto_message_field(
                &mut out,
                10,
                encode_tool_definition(name, description, &schema, false),
            );
        }
        out
    }

    fn prepare(&self, messages: &[ProviderMessage], tools: &[Value]) -> PreparedProviderRequest {
        self.prepare_with_options(messages, tools, None, true)
    }

    fn prepare_with_options(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
        system_prompt_override: Option<&str>,
        include_prompt_cache: bool,
    ) -> PreparedProviderRequest {
        let mut pending =
            self.build_pending(messages, tools, system_prompt_override, include_prompt_cache);
        // The credential travels inside the protobuf `Metadata.api_key`, never
        // in a header; `from_parts_precomputed` carries it as the scope
        // credential so credential identity + redaction still see it without
        // allocating a redundant JSON copy of the whole conversation.
        let headers = vec![
            ("content-type".to_owned(), "application/connect+proto".to_owned()),
            ("connect-protocol-version".to_owned(), "1".to_owned()),
            ("accept-encoding".to_owned(), "identity".to_owned()),
            ("user-agent".to_owned(), "connect-go/1.18.1 (go1.26.3)".to_owned()),
        ];
        let url = format!("{}{}", self.endpoint, DEVIN_CHAT_MESSAGE_PATH);
        let req_id = self.next_pending_id.fetch_add(1, Ordering::Relaxed);
        // `connect_preflight` replaces `request.body` with the framed Connect
        // envelope, so we avoid cloning the full protobuf payload here while
        // keeping `body()` non-empty and `serialized_chars` accurate.
        let serialized_chars = pending.body.len() as u64;
        let components = pending.components;
        let stable_prefixes = pending.stable_prefixes;
        let body_digest = pending.body_digest;
        let input_item_hashes = std::mem::take(&mut pending.input_item_hashes);
        let requests_reasoning = self
            .reasoning_effort
            .as_deref()
            .is_some_and(|effort| !matches!(effort, "off" | "none"));
        let request = PreparedProviderRequest::from_parts_precomputed(
            url,
            headers,
            b"devin-pending".to_vec(),
            components,
            stable_prefixes,
            input_item_hashes,
            serialized_chars,
            Some(u64::from(self.max_output_tokens)),
            requests_reasoning,
            Some(self.api_key.clone()),
            self,
        )
        .with_connect_request_id(req_id)
        .with_body_digest(body_digest)
        .with_reasoning_effort(self.reasoning_effort.clone());
        {
            let mut map = self
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if map.len() >= 64 {
                if let Some(&oldest) = map.keys().min() {
                    map.remove(&oldest);
                }
            }
            map.insert(req_id, pending);
        }
        request
    }

    /// Raw-body unary RPC: `body` is the complete protobuf request message.
    async fn unary_rpc(
        client: &reqwest::Client,
        base_url: &str,
        path: &str,
        body: Vec<u8>,
        secrets: &[String],
        operation: &str,
    ) -> Result<Vec<u8>, ProviderError> {
        let url = format!("{}{}", base_url.trim_end_matches('/'), path);
        let response = client
            .post(&url)
            .header("content-type", "application/proto")
            .header("connect-protocol-version", "1")
            .header("accept", "*/*")
            .timeout(Duration::from_secs(10))
            .body(body)
            .send()
            .await
            .map_err(|error| ProviderError::Transport {
                safe_to_retry: error.is_connect() || error.is_timeout(),
                message: format!(
                    "Devin {operation} connection: {}",
                    redact_values(&error.without_url().to_string(), secrets)
                ),
            })?;
        let status = response.status();
        let payload = response
            .bytes()
            .await
            .map_err(|error| ProviderError::Transport {
                safe_to_retry: false,
                message: format!(
                    "Devin {operation} body: {}",
                    redact_values(&error.without_url().to_string(), secrets)
                ),
            })?;
        if !status.is_success() {
            let detail = devin_http_error_detail(&payload);
            return Err(ProviderError::Http {
                status: status.as_u16(),
                retry_after: None,
                message: format!(
                    "devin {operation} error ({}): {}",
                    status.as_u16(),
                    redact_values(&detail, secrets)
                ),
            });
        }
        Ok(payload.to_vec())
    }
}

/// Bounded human-readable detail from an error body: UTF-8 text only, or a
/// Connect trailer's JSON `{error:{message}}`; binary payloads degrade to a
/// fixed note instead of leaking protobuf bytes into errors.
fn devin_http_error_detail(payload: &[u8]) -> String {
    const MAX_DETAIL_CHARS: usize = 512;
    if let Ok(text) = std::str::from_utf8(payload) {
        let trimmed = text.trim();
        if trimmed.starts_with('<') {
            return "proxy returned an HTML error page".into();
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if let Some(message) = value
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .or_else(|| value.get("message").and_then(Value::as_str))
            {
                return message.chars().take(MAX_DETAIL_CHARS).collect();
            }
        }
        return trimmed.chars().take(MAX_DETAIL_CHARS).collect();
    }
    format!("binary error body ({} bytes)", payload.len())
}

impl ProviderAdapter for DevinAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Devin
    }

    fn stream_wire(&self) -> StreamWire {
        StreamWire::Connect
    }

    fn model(&self) -> &str {
        &self.model_id
    }

    fn accepts_tool_result_images(&self) -> bool {
        self.accepts_images
    }

    fn capabilities(&self) -> ProviderCapabilities {
        // The wire carries prompt-cache options (EPHEMERAL on the system
        // prompt) and reports cache-read/write tokens in ModelUsageStats.
        ProviderCapabilities {
            supports_prompt_cache_options: true,
            reports_cache_read_tokens: true,
            reports_cache_write_tokens: true,
            ..ProviderCapabilities::default()
        }
    }

    fn cache_write_penalty_multiplier(&self) -> usize {
        let lower = self.chat_model_uid.to_ascii_lowercase();
        let model_lower = self.model_id.to_ascii_lowercase();
        if self.model_router || lower.contains("claude") || model_lower.contains("claude") {
            12
        } else {
            4
        }
    }

    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        let lower = self.model_id.to_ascii_lowercase();
        if lower.contains("fast") || lower.contains("flash") || lower.contains("haiku") || lower.contains("mini") {
            return None;
        }
        Some(("swe-1-6-fast", 200_000))
    }

    fn with_model_override(
        &self,
        mut request: PreparedProviderRequest,
        model: &str,
    ) -> PreparedProviderRequest {
        let trimmed = model.trim();
        if trimmed.is_empty() || trimmed == self.model_id {
            return request;
        }
        let mut next_digest = None;
        if let Some(id) = request.connect_request_id {
            let mut map = self
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(pending) = map.get_mut(&id) {
                let next_uid = devin_model(trimmed)
                    .map(|m| m.id.to_owned())
                    .unwrap_or_else(|| trimmed.to_owned());
                pending.chat_model_uid = next_uid.clone();
                pending.use_model_router = false;
                let digest = compute_devin_body_digest(
                    &pending.digest_ctx,
                    &next_uid,
                    self.reasoning_effort.as_deref(),
                );
                pending.body_digest = digest;
                next_digest = Some(digest);
            }
        }
        if let Some(digest) = next_digest {
            request = request.with_body_digest(digest);
        }
        request.with_routing_identity(self.kind(), self.wire_kind(), trimmed)
    }

    fn sensitive_values(&self) -> Vec<String> {
        sensitive_values_for(&self.api_key, None)
    }

    /// A subagent threads its turns on a cascade of its own. On the parent's
    /// it would interleave two conversations on one server thread, and each
    /// would evict the other's append-only prefix cache on every turn.
    fn fork_conversation(&self) -> Option<Self> {
        Some(Self {
            endpoint: self.endpoint.clone(),
            model_id: self.model_id.clone(),
            api_key: self.api_key.clone(),
            cascade_id: random_uuid(),
            max_output_tokens: self.max_output_tokens,
            system_prompt: self.system_prompt.clone(),
            response_cache_scope_id: self.response_cache_scope_id,
            model_router: self.model_router,
            reasoning_effort: self.reasoning_effort.clone(),
            chat_model_uid: self.chat_model_uid.clone(),
            parallel_tool_calls: self.parallel_tool_calls,
            accepts_images: self.accepts_images,
            history_bytes: AtomicUsize::new(0),
            next_pending_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            stream_history_bytes: Mutex::new(HashMap::new()),
            stream: Mutex::new(DevinStreamState::default()),
            assignments: global_assignments(),
            tools_memo: Arc::clone(&self.tools_memo),
            prompt_prefix_cache: Mutex::new(PromptPrefixCache::default()),
        })
    }

    fn system_prompt_for_budget(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    fn request_envelope_upper_bound_chars(&self) -> Option<u64> {
        Some(2_048)
    }

    fn response_cache_scope_id(&self) -> Option<u64> {
        self.response_cache_scope_id
    }

    fn reasoning_scope_fingerprint(&self) -> u64 {
        // Dynamic routers (`adaptive`) may switch backend models between turns,
        // so replaying signed thinking from a prior routed turn is unsafe.
        if self.model_router {
            return 0;
        }
        let auth = super::ProviderAuth::ApiKey(self.api_key.clone());
        super::provider_reasoning_scope_fingerprint(
            ProviderKind::Devin,
            &self.endpoint,
            &auth,
            &self.chat_model_uid,
        )
    }

    fn reasoning_classification(&self) -> Option<super::ReasoningClassification> {
        Some(super::ReasoningClassification::Text)
    }

    fn build_request(&self, prompt: &str) -> HttpRequest {
        // Semantic JSON view used only for cache-namespace identity; the real
        // body is built in `prepare` as protobuf.
        let body = json!({
            "provider": "devin",
            "model": self.model_id,
            "prompt": prompt,
            "system_prompt": self.system_prompt.as_deref().unwrap_or_default(),
        });
        HttpRequest {
            url: format!("{}{}", self.endpoint, DEVIN_CHAT_MESSAGE_PATH),
            headers: vec![(
                "content-type".to_owned(),
                "application/connect+proto".to_owned(),
            )],
            body: serde_json::to_string(&body).unwrap_or_default(),
        }
    }

    fn prepare_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        normalize_messages(messages)?;
        Ok(self.prepare(messages, tools))
    }

    fn prepare_compaction_request_checked(
        &self,
        messages: &[ProviderMessage],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        normalize_messages(messages)?;
        Ok(self.prepare_with_options(
            messages,
            &[],
            Some(crate::context::SUMMARIZATION_SYSTEM_PROMPT),
            false,
        ))
    }

    fn connect_preflight<'a>(
        &'a self,
        client: &'a reqwest::Client,
        request: PreparedProviderRequest,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<PreparedProviderRequest, ProviderError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let pending = {
                let mut map = self
                    .pending
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                match request.connect_request_id {
                    Some(id) => map.remove(&id),
                    None => map.keys().next().copied().and_then(|id| map.remove(&id)),
                }
            }
            .ok_or_else(|| ProviderError::InvalidResponse {
                message: "devin: prepared request carried no pending body".into(),
            })?;
            if let Some(id) = request.connect_request_id {
                let mut hist = self
                    .stream_history_bytes
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if hist.len() >= 64 {
                    if let Some(&oldest) = hist.keys().min() {
                        hist.remove(&oldest);
                    }
                }
                hist.insert(id, pending.history_bytes);
            }

            let (mut user_jwt, mut base_url) = self.resolve_user_jwt(client, false, false).await?;

            // Router uids resolve through AssignModel on the same cascade id.
            // Tool-continuation turns repeat the router input, so a still-valid
            // assignment for it is reused instead of a serial round trip.
            let auth_scope = jwt_cache_key(&self.endpoint, &self.api_key);
            let (chat_model_uid, assignment_jwt) = if pending.use_model_router {
                if let Some(assigned) = self
                    .assignments
                    .get(&AssignmentMemo::key(&auth_scope, &pending))
                {
                    assigned
                } else {
                    let assign_res = self
                        .assign_model(client, &base_url, &user_jwt, &pending)
                        .await;
                    let assigned = match assign_res {
                        Ok(assigned) => assigned,
                        Err(ProviderError::Http {
                            status: 401 | 403, ..
                        }) => {
                            invalidate_cached_jwt(&self.endpoint, &self.api_key);
                            self.assignments.clear_cascade(&pending.cascade_id);
                            (user_jwt, base_url) = self.resolve_user_jwt(client, true, false).await?;
                            self.assign_model(client, &base_url, &user_jwt, &pending)
                                .await?
                        }
                        Err(err) => return Err(err),
                    };
                    self.assignments.insert(
                        AssignmentMemo::key(&auth_scope, &pending),
                        &pending.cascade_id,
                        &assigned.0,
                        &assigned.1,
                    );
                    assigned
                }
            } else {
                (pending.chat_model_uid.clone(), String::new())
            };

            // Splice auth + resolved model into the request: field 1 metadata
            // (with user_jwt), field 21 chat_model_uid, field 26 assignment jwt,
            // then the pending body — field order is immaterial to protobuf.
            // Connect streaming wraps the protobuf message in its envelope,
            // written in place (one copy of the pending body).
            let tools = self.encoded_tools(&pending.tools, pending.tools_fp, &chat_model_uid);
            let framed = frame_chat_message(
                &encode_cli_metadata(&self.api_key, &user_jwt),
                &chat_model_uid,
                &assignment_jwt,
                &pending.body,
                &tools,
            );

            let mut request = request
                .with_url_and_body(format!("{}{}", base_url, DEVIN_CHAT_MESSAGE_PATH), framed);
            request.push_sensitive_value(user_jwt);
            if !assignment_jwt.is_empty() {
                request.push_sensitive_value(assignment_jwt);
            }
            Ok(request)
        })
    }

    fn new_connect_parser(
        &self,
        request: &PreparedProviderRequest,
    ) -> Option<Box<dyn ConnectFrameParser>> {
        let history_bytes = request
            .connect_request_id
            .and_then(|id| {
                self.stream_history_bytes
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&id)
            })
            .unwrap_or_else(|| self.history_bytes.load(Ordering::Relaxed));
        Some(Box::new(DevinConnectParser {
            model_id: self.model_id.clone(),
            cascade_id: self.cascade_id.clone(),
            jwt_key: jwt_cache_key(&self.endpoint, &self.api_key),
            persist_jwt_on_disk: should_persist_jwt_for_endpoint(&self.endpoint),
            response_cache_scope_id: self.response_cache_scope_id,
            reasoning_scope_fingerprint: self.reasoning_scope_fingerprint(),
            sensitive_values: self.sensitive_values(),
            history_bytes,
            state: DevinStreamState::default(),
            assignments: Arc::clone(&self.assignments),
            compressed_url: request
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(super::CONNECT_CONTENT_ENCODING))
                .then(|| request.url.clone()),
        }))
    }

    fn on_http_error(&self, status: u16) {
        // A rejected chat request may stem from a stale assignment: the next
        // attempt asks the router again.
        self.assignments.clear_cascade(&self.cascade_id);
        if matches!(status, 401 | 403) {
            invalidate_cached_jwt(&self.endpoint, &self.api_key);
        }
    }

    fn parse_connect_frame(
        &self,
        payload: &[u8],
        trailer: bool,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let sensitive_values = self.sensitive_values();
        let ctx = FrameParseCtx {
            model_id: &self.model_id,
            response_cache_scope_id: self.response_cache_scope_id,
            reasoning_scope_fingerprint: self.reasoning_scope_fingerprint(),
            sensitive_values: &sensitive_values,
            history_bytes: self.history_bytes.load(Ordering::Relaxed),
        };
        let mut state = self.lock_stream();
        let parsed = parse_connect_frame_with_state(&ctx, &mut state, payload, trailer);
        if trailer && parsed.is_err() {
            self.assignments.clear_cascade(&self.cascade_id);
            if is_auth_rejection_trailer(payload) {
                invalidate_cached_jwt(&self.endpoint, &self.api_key);
            }
        }
        parsed
    }

    fn parse_event(&self, _value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        Err(ProviderError::InvalidResponse {
            message: "devin: SSE events are not part of the Connect wire".into(),
        })
    }
}

struct FrameParseCtx<'a> {
    model_id: &'a str,
    response_cache_scope_id: Option<u64>,
    reasoning_scope_fingerprint: u64,
    sensitive_values: &'a [String],
    history_bytes: usize,
}

struct DevinConnectParser {
    model_id: String,
    cascade_id: String,
    jwt_key: [u8; 32],
    persist_jwt_on_disk: bool,
    response_cache_scope_id: Option<u64>,
    reasoning_scope_fingerprint: u64,
    sensitive_values: Vec<String>,
    history_bytes: usize,
    state: DevinStreamState,
    assignments: Arc<AssignmentMemo>,
    /// URL of a request sent with an opt-in compressed envelope; a trailer
    /// refusing the encoding marks its origin so the retry goes uncompressed.
    compressed_url: Option<String>,
}

fn is_auth_rejection_trailer(payload: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(payload) else {
        return false;
    };
    let Some(code) = value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    code.eq_ignore_ascii_case("unauthenticated") || code.eq_ignore_ascii_case("permission_denied")
}

/// A Connect trailer refusing the request's compression (`unimplemented` or
/// `invalid_argument` naming the encoding), as Connect servers answer an unknown codec.
fn is_compression_refusal(payload: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(payload) else {
        return false;
    };
    let Some(error) = value.get("error") else {
        return false;
    };
    let code = error.get("code").and_then(Value::as_str).unwrap_or_default();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    (code.eq_ignore_ascii_case("unimplemented") || code.eq_ignore_ascii_case("invalid_argument"))
        && (message.contains("compress") || message.contains("encoding") || message.contains("gzip"))
}

impl ConnectFrameParser for DevinConnectParser {
    fn parse_frame(
        &mut self,
        payload: &[u8],
        trailer: bool,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        let ctx = FrameParseCtx {
            model_id: &self.model_id,
            response_cache_scope_id: self.response_cache_scope_id,
            reasoning_scope_fingerprint: self.reasoning_scope_fingerprint,
            sensitive_values: &self.sensitive_values,
            history_bytes: self.history_bytes,
        };
        let parsed = parse_connect_frame_with_state(&ctx, &mut self.state, payload, trailer);
        // A stream the server rejected (auth, stale or invalid assignment)
        // must not keep feeding the memoized assignment or stale JWT to the next turn.
        if trailer && parsed.is_err() {
            if let Some(url) = &self.compressed_url {
                if is_compression_refusal(payload) {
                    super::note_request_compression_rejected(url);
                    // Refused before any work: keep the memoized assignment and retry uncompressed.
                    return Err(ProviderError::TransientRemote {
                        message: "devin refused the compressed request; retrying uncompressed"
                            .into(),
                    });
                }
            }
            self.assignments.clear_cascade(&self.cascade_id);
            if is_auth_rejection_trailer(payload) {
                invalidate_cached_jwt_key(&self.jwt_key, self.persist_jwt_on_disk);
            }
        }
        parsed
    }
}

fn parse_connect_frame_with_state(
    ctx: &FrameParseCtx<'_>,
    state: &mut DevinStreamState,
    payload: &[u8],
    trailer: bool,
) -> Result<Vec<ProviderEvent>, ProviderError> {
    if trailer {
        return parse_trailer_with_state(ctx, state, payload);
    }
    let delta = decode_chat_delta(payload);
    let mut events = Vec::new();
    if !delta.delta_signature.is_empty() {
        if delta.delta_signature.starts_with(&state.signature) {
            state.signature = delta.delta_signature;
        } else {
            state.signature.push_str(&delta.delta_signature);
        }
    }
    if !delta.delta_thinking.is_empty() {
        state.saw_output = true;
        if !state.reasoning_open {
            state.reasoning_open = true;
            events.push(ProviderEvent::ReasoningStarted);
        }
        let provenance = ctx.reasoning_scope_fingerprint;
        if provenance != 0 {
            if let Some(scope_id) = ctx.response_cache_scope_id {
                events.push(ProviderEvent::ChatReasoning(super::ChatReasoning {
                    scope_id,
                    model: ctx.model_id.to_owned(),
                    provenance,
                    content: delta.delta_thinking.clone(),
                    details: Vec::new(),
                }));
            }
        }
        events.push(ProviderEvent::ReasoningDelta(delta.delta_thinking));
    }
    if !delta.delta_text.is_empty() {
        state.saw_output = true;
        if state.reasoning_open {
            state.reasoning_open = false;
            events.push(ProviderEvent::ReasoningEnded);
        }
        events.push(ProviderEvent::TextDelta(delta.delta_text));
    }
    for (id, name, args) in delta.tool_calls {
        let call_id = if !id.is_empty() {
            if let Some(prev_id) = state.last_tool_id.as_deref() {
                if prev_id != id
                    && state.tool_args.get(prev_id).is_some_and(String::is_empty)
                {
                    // Close an earlier zero-arg tool call as soon as the next
                    // tool call begins so speculative execution does not wait
                    // for the end-of-stream trailer.
                    if let Some(&prev_idx) = state.tool_indices.get(prev_id) {
                        state
                            .tool_args
                            .insert(prev_id.to_owned(), "{}".to_owned());
                        events.push(ProviderEvent::ToolCallDelta {
                            index: Some(prev_idx),
                            id: Some(prev_id.to_owned()),
                            name: state.tool_names.get(prev_id).cloned(),
                            arguments: "{}".to_owned(),
                        });
                    }
                }
            }
            state.last_tool_id = Some(id.clone());
            id
        } else {
            match state.last_tool_id.clone() {
                Some(id) => id,
                None => continue,
            }
        };
        state.saw_output = true;
        let first_fragment = !state.tool_names.contains_key(&call_id);
        if !name.is_empty() {
            state.tool_names.insert(call_id.clone(), name);
        }
        // arguments_json may arrive cumulative (replace) or chunked (append).
        // Mutate the accumulated buffer in-place to avoid O(N^2) cloning/formatting,
        // and only treat a frame as cumulative when it strictly extends a non-trivial
        // prefix (prevents 1-byte repeated chunks like "{" + "{" from corrupting JSON).
        let entry = state.tool_args.entry(call_id.clone()).or_default();
        let prev_len = entry.len();
        let delta_args = if prev_len >= 2 && args.len() > prev_len && args.starts_with(entry.as_str())
        {
            let delta = args[prev_len..].to_owned();
            *entry = args;
            delta
        } else if prev_len >= 2 && args == entry.as_str() {
            String::new()
        } else {
            entry.push_str(&args);
            args
        };
        if first_fragment || !delta_args.is_empty() {
            let next_slot = state.tool_indices.len() as u32;
            let slot_index = *state
                .tool_indices
                .entry(call_id.clone())
                .or_insert(next_slot);
            events.push(ProviderEvent::ToolCallDelta {
                index: Some(slot_index),
                id: Some(call_id.clone()),
                name: state.tool_names.get(&call_id).cloned(),
                arguments: delta_args,
            });
        }
    }
    if delta.stop_reason != 0 {
        state.stop_reason = delta.stop_reason;
    }
    if delta.has_usage {
        state.has_usage = true;
        // `input_tokens` excludes cache reads and writes on this wire; the server
        // re-sends cumulative totals, while `UsagePartial` is additive.
        state.usage.uncached_input_tokens = delta.input_tokens;
        state.usage.cache_write_tokens = delta.cache_write_tokens;
        state.usage.cache_read_tokens = delta.cache_read_tokens;
        state.usage.output_tokens = delta.output_tokens;
        let total_input = state.usage.total_input_tokens();
        let input_delta = total_input.saturating_sub(state.input_tokens_reported);
        let output_delta = delta
            .output_tokens
            .saturating_sub(state.output_tokens_reported);
        state.input_tokens_reported = state.input_tokens_reported.max(total_input);
        state.output_tokens_reported = state.output_tokens_reported.max(delta.output_tokens);
        let input_complete = !state.input_complete_reported && total_input > 0;
        state.input_complete_reported |= input_complete;
        events.push(ProviderEvent::UsagePartial {
            input_tokens: input_delta,
            output_tokens: output_delta,
            input_complete,
            output_complete: false,
        });
    }
    Ok(events)
}

fn parse_trailer_with_state(
    ctx: &FrameParseCtx<'_>,
    state: &mut DevinStreamState,
    payload: &[u8],
) -> Result<Vec<ProviderEvent>, ProviderError> {
    let text = String::from_utf8_lossy(payload);
    let text = text.trim();
    if !text.is_empty() {
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            if let Some(error) = value.get("error") {
                let code = error
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("provider rejected the stream");
                let message = redact_values(message, ctx.sensitive_values);
                let is_large_history = code.eq_ignore_ascii_case("invalid_argument")
                    && message.to_ascii_lowercase().contains("internal error")
                    && !state.saw_output
                    && ctx.history_bytes >= LARGE_HISTORY_RECOVERY_BYTES;
                if is_large_history {
                    return Err(ProviderError::Api {
                        metadata: Box::new(super::ProviderErrorMetadata {
                            status: None,
                            code: Some("context_length_exceeded".to_owned()),
                            error_type: None,
                            detail_code: None,
                            retry_after: None,
                        }),
                        message: format!("devin stream rejected ({code}): {message}"),
                    });
                }
                let transient = matches!(
                    code,
                    "internal" | "unavailable" | "resource_exhausted" | "deadline_exceeded"
                );
                return Err(if transient {
                    ProviderError::TransientRemote {
                        message: format!("devin stream rejected ({code}): {message}"),
                    }
                } else {
                    ProviderError::Api {
                        metadata: Box::new(super::ProviderErrorMetadata {
                            status: None,
                            code: Some(code.to_owned()),
                            error_type: None,
                            detail_code: None,
                            retry_after: None,
                        }),
                        message: format!("devin stream rejected ({code}): {message}"),
                    }
                });
            }
        }
    }
    state.saw_trailer = true;
    let mut events = Vec::new();
    if state.reasoning_open {
        state.reasoning_open = false;
        events.push(ProviderEvent::ReasoningEnded);
    }
    if !state.signature.is_empty() {
        let provenance = ctx.reasoning_scope_fingerprint;
        if provenance != 0 {
            if let Some(scope_id) = ctx.response_cache_scope_id {
                events.push(ProviderEvent::ChatReasoning(super::ChatReasoning {
                    scope_id,
                    model: ctx.model_id.to_owned(),
                    provenance,
                    content: String::new(),
                    details: vec![json!({ "signature": state.signature })],
                }));
            }
        }
    }
    // Arguments already streamed as deltas; a call without any still needs
    // valid JSON to execute.
    let empty_calls = state
        .tool_args
        .iter()
        .filter(|(_, arguments)| arguments.is_empty())
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    for id in empty_calls {
        let slot_index = state.tool_indices.get(&id).copied();
        events.push(ProviderEvent::ToolCallDelta {
            index: slot_index,
            id: Some(id),
            name: None,
            arguments: "{}".to_owned(),
        });
    }
    if state.has_usage {
        let total_input = state.usage.total_input_tokens();
        let input_delta = total_input.saturating_sub(state.input_tokens_reported);
        let output_delta = state
            .usage
            .output_tokens
            .saturating_sub(state.output_tokens_reported);
        let input_complete = !state.input_complete_reported;
        events.push(ProviderEvent::UsagePartial {
            input_tokens: input_delta,
            output_tokens: output_delta,
            input_complete,
            output_complete: true,
        });
        events.push(ProviderEvent::UsageBreakdown { usage: state.usage });
        events.push(ProviderEvent::Usage {
            input_tokens: 0,
            output_tokens: 0,
        });
    }
    let reason = if !state.tool_names.is_empty() {
        "tool_use"
    } else if state.stop_reason == STOP_REASON_MAX_TOKENS {
        "max_tokens"
    } else {
        "stop"
    };
    events.push(ProviderEvent::Stopped {
        reason: reason.to_owned(),
    });
    Ok(events)
}

impl DevinAdapter {
    async fn resolve_user_jwt(
        &self,
        client: &reqwest::Client,
        force_refresh: bool,
        prewarm_custom_base: bool,
    ) -> Result<(String, String), ProviderError> {
        let key = jwt_cache_key(&self.endpoint, &self.api_key);
        if !force_refresh {
            if let Some((user_jwt, base_url, needs_refresh)) =
                lookup_cached_jwt_async(&self.endpoint, &self.api_key).await
            {
                if needs_refresh {
                    trigger_background_jwt_refresh(&self.endpoint, &self.api_key);
                }
                return Ok((user_jwt, base_url));
            }
        }
        // Singleflight: coalesce concurrent cold-cache and forced-refresh GetUserJwt
        // calls into a single RPC and share both success and failure across waiters (`AG-12`).
        let mut leader_guard = loop {
            let waiter = {
                let mut map = JWT_INFLIGHT
                    .get_or_init(|| Mutex::new(HashMap::new()))
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = map.get(&key) {
                    Some(existing.subscribe())
                } else {
                    let (tx, _) = tokio::sync::watch::channel(JwtInflightState::Pending);
                    let tx = Arc::new(tx);
                    map.insert(key, Arc::clone(&tx));
                    break JwtInflightGuard {
                        key,
                        tx,
                        outcome: None,
                    };
                }
            };
            if let Some(mut rx) = waiter {
                if matches!(*rx.borrow(), JwtInflightState::Pending) {
                    let _ = tokio::time::timeout(Duration::from_secs(12), rx.changed()).await;
                }
                match rx.borrow().clone() {
                    JwtInflightState::Ready { user_jwt, base_url } => {
                        return Ok((user_jwt, base_url));
                    }
                    JwtInflightState::Failed { kind, message } => {
                        return Err(kind.into_error(message));
                    }
                    JwtInflightState::Pending => {}
                }
            }
        };
        let secrets = sensitive_values_for(&self.api_key, None);
        let outcome = self
            .fetch_user_jwt(client, &key, prewarm_custom_base, &secrets)
            .await;
        leader_guard.set_result(&outcome);
        outcome
    }

    async fn fetch_user_jwt(
        &self,
        client: &reqwest::Client,
        key: &[u8; 32],
        prewarm_custom_base: bool,
        secrets: &[String],
    ) -> Result<(String, String), ProviderError> {
        let jwt_payload = Self::unary_rpc(
            client,
            &self.endpoint,
            DEVIN_AUTH_PATH,
            unary_request_body(encode_cli_metadata(&self.api_key, "")),
            secrets,
            "auth",
        )
        .await?;
        let jwt = decode_unary(&jwt_payload, decode_get_user_jwt).ok_or_else(|| {
            ProviderError::InvalidResponse {
                message: "Devin auth error: GetUserJwt returned an empty user JWT".into(),
            }
        })?;
        let base_url = if jwt.custom_api_server_url.trim().is_empty() {
            self.endpoint.clone()
        } else {
            jwt.custom_api_server_url
                .trim()
                .trim_end_matches('/')
                .to_owned()
        };
        if prewarm_custom_base && base_url != self.endpoint {
            super::prewarm_connection(&base_url, super::PRODUCTION_CONNECT_TIMEOUT);
        }
        let ttl = jwt_cache_ttl(&jwt.user_jwt);
        if ttl > Duration::ZERO {
            let gen = bump_jwt_gen(key);
            let now = Instant::now();
            let cache = JWT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            let mut guard = cache.lock().unwrap_or_else(|error| error.into_inner());
            if guard.len() >= 32 {
                guard.retain(|_, entry| entry.expires_at > now);
                if guard.len() >= 32 {
                    if let Some(evict) = guard.keys().next().copied() {
                        guard.remove(&evict);
                    }
                }
            }
            guard.insert(
                *key,
                CachedDevinJwt {
                    user_jwt: jwt.user_jwt.clone(),
                    base_url: base_url.clone(),
                    expires_at: now + ttl,
                    refresh_after: jwt_refresh_after(now, ttl),
                },
            );
            drop(guard);
            if should_persist_jwt_for_endpoint(&self.endpoint) {
                let persist_key = *key;
                let persist_jwt = jwt.user_jwt.clone();
                let persist_base = base_url.clone();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn_blocking(move || {
                        persist_jwt_to_disk_gen(
                            &persist_key,
                            gen,
                            &persist_jwt,
                            &persist_base,
                            ttl,
                        );
                    });
                } else {
                    persist_jwt_to_disk_gen(key, gen, &persist_jwt, &persist_base, ttl);
                }
            }
        }
        Ok((jwt.user_jwt, base_url))
    }

    async fn assign_model(
        &self,
        client: &reqwest::Client,
        base_url: &str,
        user_jwt: &str,
        pending: &PendingChatBody,
    ) -> Result<(String, String), ProviderError> {
        let mut assign_body = Vec::with_capacity(512);
        proto_len_field(
            &mut assign_body,
            1,
            &encode_cli_metadata(&self.api_key, user_jwt),
        );
        proto_string_field(&mut assign_body, 2, &pending.chat_model_uid);
        proto_string_field(&mut assign_body, 3, &pending.cascade_id);
        proto_message_field(&mut assign_body, 5, pending.router_prompt.clone());
        let secrets = sensitive_values_for(&self.api_key, Some(user_jwt));
        let assign_payload = Self::unary_rpc(
            client,
            base_url,
            DEVIN_ASSIGN_MODEL_PATH,
            assign_body,
            &secrets,
            "AssignModel",
        )
        .await?;
        let assignment = decode_unary(&assign_payload, decode_assign_model).ok_or_else(|| {
            ProviderError::InvalidResponse {
                message: "Devin AssignModel returned no assignment JWT and model uid".into(),
            }
        })?;
        Ok((assignment.model_uid, assignment.assignment_jwt))
    }
}

fn sensitive_values_for(api_key: &str, user_jwt: Option<&str>) -> Vec<String> {
    let mut values = Vec::new();
    let mut push = |val: String| {
        if !val.is_empty() && !values.contains(&val) {
            values.push(val);
        }
    };
    push(api_key.to_owned());
    push(api_key.trim().to_owned());
    let encoded = encode_devin_credential(api_key);
    if let Some(raw) = encoded.strip_prefix(DEVIN_SESSION_TOKEN_PREFIX) {
        push(raw.to_owned());
    }
    push(encoded);
    if let Some(jwt) = user_jwt {
        push(jwt.to_owned());
        push(jwt.trim().to_owned());
    }
    values
}

/// `GetUserJwt`/`GetCliModelConfigs` request bodies are a single field-1
/// metadata message; kept as a helper so every unary call encodes identically.
fn unary_request_body(metadata: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(metadata.len() + 8);
    proto_len_field(&mut out, 1, &metadata);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_prefixes_jwt_shape_only() {
        assert_eq!(
            encode_devin_credential("a.b.c"),
            "devin-session-token$a.b.c"
        );
        assert_eq!(encode_devin_credential("sk-ws-abc"), "sk-ws-abc");
        assert_eq!(
            encode_devin_credential("devin-session-token$x.y.z"),
            "devin-session-token$x.y.z"
        );
    }

    #[test]
    fn metadata_encodes_expected_fields() {
        let bytes = encode_cli_metadata("key", "jwt");
        let fields = ProtoCursor::new(&bytes).fields();
        let get = |number: u32| {
            fields
                .iter()
                .find(|field| field.number == number)
                .map(|field| field.string().to_owned())
        };
        assert_eq!(get(1).as_deref(), Some("devin-cli"));
        assert_eq!(get(3).as_deref(), Some("key"));
        assert_eq!(get(21).as_deref(), Some("jwt"));
        assert_eq!(get(28).as_deref(), Some("chisel"));
    }

    #[test]
    fn packed_displays_encode() {
        let bytes = encode_discovery_metadata("k");
        let has_displays = ProtoCursor::new(&bytes)
            .fields()
            .into_iter()
            .any(|field| field.number == 30);
        assert!(has_displays);
    }

    #[test]
    fn model_id_shape() {
        assert!(is_devin_model_id("swe-2"));
        assert!(is_devin_model_id("claude-sonnet-4-6"));
        assert!(!is_devin_model_id(""));
        assert!(!is_devin_model_id("has space"));
    }

    fn family_config(uid: &str, family: &str, effort: &str, default: bool) -> Vec<u8> {
        let mut value = Vec::new();
        proto_string_field(&mut value, 2, effort);
        let mut entry = Vec::new();
        proto_string_field(&mut entry, 1, "Reasoning Effort");
        proto_message_field(&mut entry, 2, value);
        let mut metadata = Vec::new();
        proto_string_field(&mut metadata, 1, family);
        proto_message_field(&mut metadata, 2, entry);
        let mut config = Vec::new();
        proto_string_field(&mut config, 1, uid);
        proto_string_field(&mut config, 22, uid);
        proto_message_field(&mut config, 30, metadata);
        proto_bool_field(&mut config, 31, default);
        config
    }

    #[test]
    fn family_lanes_collapse_into_one_model_with_effort_routes() {
        let mut payload = Vec::new();
        for (uid, effort, default) in [
            ("gpt-5-6-sol-low", "Low", false),
            ("gpt-5-6-sol-high", "High", true),
            ("gpt-5-6-sol-xhigh", "X High", false),
        ] {
            proto_message_field(
                &mut payload,
                1,
                family_config(uid, "GPT-5.6 Sol", effort, default),
            );
        }
        let entries = normalize_model_configs(&payload);
        assert_eq!(entries.len(), 1);
        let family = &entries[0];
        assert_eq!(family.id, "gpt-5-6-sol");
        assert_eq!(family.name, "GPT-5.6 Sol");
        assert_eq!(family.chat_model_uid(None), "gpt-5-6-sol-high");
        assert_eq!(family.chat_model_uid(Some("low")), "gpt-5-6-sol-low");
        assert_eq!(family.chat_model_uid(Some("xhigh")), "gpt-5-6-sol-xhigh");
        let invalid = DevinAdapter::new(
            DEVIN_DEFAULT_BASE_URL,
            "gpt-5-6-sol",
            "key",
            Some("ultra"),
        )
        .unwrap()
        .with_catalog_entry(family);
        assert!(invalid.is_err(), "invalid effort must not fall back to the default lane");
        let valid = DevinAdapter::new(
            DEVIN_DEFAULT_BASE_URL,
            "gpt-5-6-sol",
            "key",
            Some("xhigh"),
        )
        .unwrap()
        .with_catalog_entry(family)
        .unwrap();
        assert_eq!(valid.chat_model_uid, "gpt-5-6-sol-xhigh");
    }

    #[test]
    fn explicit_off_effort_uses_its_declared_route() {
        let entry = DevinCatalogEntry {
            id: "claude-opus-4-6".into(),
            request_model: Some("claude-opus-4-6-high".into()),
            effort_routes: vec![
                ("off".into(), "claude-opus-4-6-off".into()),
                ("high".into(), "claude-opus-4-6-high".into()),
            ],
            ..DevinCatalogEntry::default()
        };
        let adapter = DevinAdapter::new(
            DEVIN_DEFAULT_BASE_URL,
            "claude-opus-4-6",
            "key",
            Some("off"),
        )
        .unwrap()
        .with_catalog_entry(&entry)
        .unwrap();
        assert_eq!(adapter.chat_model_uid, "claude-opus-4-6-off");
        let default = DevinAdapter::new(
            DEVIN_DEFAULT_BASE_URL,
            "claude-opus-4-6",
            "key",
            None,
        )
        .unwrap()
        .with_catalog_entry(&entry)
        .unwrap();
        assert_eq!(default.chat_model_uid, "claude-opus-4-6-high");
    }

    #[test]
    fn account_default_wins_inside_its_family() {
        let mut payload = Vec::new();
        proto_message_field(&mut payload, 1, family_config("f-low", "F", "Low", true));
        proto_message_field(&mut payload, 1, family_config("f-high", "F", "High", false));
        let mut default = Vec::new();
        proto_string_field(&mut default, 3, "f-high");
        proto_message_field(&mut payload, 3, default);
        let entries = normalize_model_configs(&payload);
        assert!(entries[0].default);
        assert_eq!(entries[0].chat_model_uid(None), "f-high");
    }

    #[test]
    fn fusion_pairings_are_excluded_from_catalog() {
        let config = |uid: &str, output: u64| {
            let mut info = Vec::new();
            proto_varint_field(&mut info, 13, output);
            let mut config = Vec::new();
            proto_string_field(&mut config, 22, uid);
            proto_message_field(&mut config, 23, info);
            config
        };
        let mut payload = Vec::new();
        proto_message_field(&mut payload, 1, config("swe-2", 1000));
        proto_message_field(&mut payload, 1, config("fusion-swe-2-fast-sidekick-a", 0));
        proto_message_field(&mut payload, 1, config("fusion-gone-sidekick-a", 0));
        let entries = normalize_model_configs(&payload);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, "swe-2");
        assert!(is_fusion_devin_model_id("fusion-swe-2-fast-sidekick-a"));
        assert!(is_fusion_devin_model_id("Fusion-Test"));
        assert!(!is_fusion_devin_model_id("swe-2"));
    }

    #[test]
    fn unauthenticated_trailer_invalidates_cached_jwt() {
        let endpoint = "https://jwt-invalidation.devin.test";
        let api_key = "test-invalid-jwt-key";
        let key = jwt_cache_key(endpoint, api_key);
        let now = Instant::now();
        JWT_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap()
            .insert(
                key,
                CachedDevinJwt {
                    user_jwt: "stale-jwt".into(),
                    base_url: endpoint.into(),
                    expires_at: now + Duration::from_secs(300),
                    refresh_after: now + Duration::from_secs(200),
                },
            );
        assert!(lookup_cached_jwt_ram(endpoint, api_key).is_some());
        let adapter = DevinAdapter::new(endpoint, "swe-1-6", api_key, None).unwrap();
        let req = adapter.prepare(&[ProviderMessage::user("hi")], &[]);
        let mut parser = adapter.new_connect_parser(&req).unwrap();
        let err = parser
            .parse_frame(br#"{"error":{"code":"unauthenticated","message":"expired"}}"#, true)
            .unwrap_err();
        assert!(format!("{err:?}").contains("unauthenticated"));
        assert!(lookup_cached_jwt_ram(endpoint, api_key).is_none());
    }

    #[test]
    fn router_needs_no_harness_and_missing_output_cap_defaults() {
        let mut info = Vec::new();
        proto_varint_field(&mut info, 22, DISPLAY_OPTION_MODEL_ROUTER);
        let mut router = Vec::new();
        proto_string_field(&mut router, 22, "adaptive");
        proto_message_field(&mut router, 23, info);
        let mut payload = Vec::new();
        proto_message_field(&mut payload, 1, router);
        let entries = normalize_model_configs(&payload);
        assert!(entries[0].model_router);
        assert_eq!(entries[0].max_output_tokens, 64_000);
        assert_eq!(entries[0].context_window, 200_000);
    }

    #[test]
    fn tool_call_ids_are_sanitized_and_capped() {
        assert_eq!(wire_tool_call_id("call|item.1"), "call_item_1");
        assert_eq!(wire_tool_call_id(&"a".repeat(64)).len(), 40);
    }

    #[test]
    fn gemini_schema_types_become_scalar() {
        let mut schema = json!({"properties": {"a": {"type": ["number", "null"]}}});
        scalarize_schema_types(&mut schema);
        assert_eq!(
            schema["properties"]["a"],
            json!({"type": "number", "nullable": true})
        );
        assert!(is_gemini_uid("MODEL_GOOGLE_GEMINI_2_5_PRO"));
        assert!(is_gemini_uid("gemini-3-1-pro"));
        assert!(!is_gemini_uid("swe-1-6"));
    }

    fn adapter() -> DevinAdapter {
        DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6", "key", None).unwrap()
    }

    #[test]
    fn tool_call_streams_as_identified_delta_without_a_second_call() {
        let adapter = adapter();
        let mut frame = Vec::new();
        proto_message_field(&mut frame, 6, encode_tool_call("call-1", "read", ""));
        let events = adapter.parse_connect_frame(&frame, false).unwrap();
        assert!(matches!(
            events.as_slice(),
            [ProviderEvent::ToolCallDelta { id: Some(id), name: Some(name), .. }]
                if id == "call-1" && name == "read"
        ));
        let events = adapter.parse_connect_frame(b"{}", true).unwrap();
        assert!(!events
            .iter()
            .any(|event| matches!(event, ProviderEvent::ToolCall { .. })));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::ToolCallDelta { arguments, .. } if arguments == "{}"
        )));
        assert!(matches!(
            events.last(),
            Some(ProviderEvent::Stopped { reason }) if reason == "tool_use"
        ));
    }

    #[test]
    fn input_tokens_exclude_cache_on_this_wire() {
        let adapter = adapter();
        let mut usage = Vec::new();
        proto_varint_field(&mut usage, 2, 10);
        proto_varint_field(&mut usage, 3, 4);
        proto_varint_field(&mut usage, 4, 2);
        proto_varint_field(&mut usage, 5, 30);
        let mut frame = Vec::new();
        proto_message_field(&mut frame, 7, usage);
        let partials = adapter.parse_connect_frame(&frame, false).unwrap();
        assert!(partials.iter().any(|event| matches!(
            event,
            ProviderEvent::UsagePartial {
                input_tokens: 42,
                output_tokens: 4,
                input_complete: true,
                output_complete: false,
            }
        )));
        let events = adapter.parse_connect_frame(b"", true).unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::UsageBreakdown { usage }
                if usage.total_input_tokens() == 42 && usage.output_tokens == 4
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Usage { input_tokens: 0, output_tokens: 0 }
        )));
    }

    #[test]
    fn cumulative_usage_wire_frames_become_additive_deltas() {
        let adapter = adapter();
        let usage_frame = |input: u64, output: u64, cache_write: u64, cache_read: u64| {
            let mut usage = Vec::new();
            proto_varint_field(&mut usage, 2, input);
            proto_varint_field(&mut usage, 3, output);
            proto_varint_field(&mut usage, 4, cache_write);
            proto_varint_field(&mut usage, 5, cache_read);
            let mut frame = Vec::new();
            proto_message_field(&mut frame, 7, usage);
            frame
        };
        let first = adapter
            .parse_connect_frame(&usage_frame(10, 4, 2, 30), false)
            .unwrap();
        assert!(first.iter().any(|event| matches!(
            event,
            ProviderEvent::UsagePartial {
                input_tokens: 42,
                output_tokens: 4,
                input_complete: true,
                output_complete: false,
            }
        )));
        let second = adapter
            .parse_connect_frame(&usage_frame(20, 9, 4, 60), false)
            .unwrap();
        assert!(second.iter().any(|event| matches!(
            event,
            ProviderEvent::UsagePartial {
                input_tokens: 42,
                output_tokens: 5,
                input_complete: false,
                output_complete: false,
            }
        )));
        let final_events = adapter.parse_connect_frame(b"", true).unwrap();
        assert!(final_events.iter().any(|event| matches!(
            event,
            ProviderEvent::UsagePartial {
                input_tokens: 0,
                output_tokens: 0,
                input_complete: false,
                output_complete: true,
            }
        )));
        assert!(final_events.iter().any(|event| matches!(
            event,
            ProviderEvent::Usage { input_tokens: 0, output_tokens: 0 }
        )));
    }

    #[test]
    fn large_history_rejection_is_context_overflow_only_before_output() {
        let adapter = adapter();
        let trailer = br#"{"error":{"code":"invalid_argument","message":"an internal error occurred"}}"#;
        let is_overflow = |error: ProviderError| {
            matches!(error, ProviderError::Api { metadata, .. }
                if metadata.code.as_deref() == Some("context_length_exceeded"))
        };
        assert!(!is_overflow(adapter.parse_connect_frame(trailer, true).unwrap_err()));
        adapter
            .history_bytes
            .store(LARGE_HISTORY_RECOVERY_BYTES, Ordering::Relaxed);
        assert!(is_overflow(adapter.parse_connect_frame(trailer, true).unwrap_err()));
        let mut frame = Vec::new();
        proto_string_field(&mut frame, 3, "partial");
        adapter.parse_connect_frame(&frame, false).unwrap();
        assert!(!is_overflow(adapter.parse_connect_frame(trailer, true).unwrap_err()));
    }

    #[test]
    fn thinking_and_signature_replay_on_the_same_scope() {
        let adapter = adapter().with_response_cache_scope_id(9);
        let mut frame = Vec::new();
        proto_string_field(&mut frame, 9, "plan");
        proto_string_field(&mut frame, 10, "sig");
        let mut states = adapter.parse_connect_frame(&frame, false).unwrap();
        states.extend(adapter.parse_connect_frame(b"", true).unwrap());
        let mut reasoning = None::<super::super::ChatReasoning>;
        for event in states {
            if let ProviderEvent::ChatReasoning(state) = event {
                match reasoning.as_mut() {
                    Some(previous) => {
                        previous.content.push_str(&state.content);
                        previous.details.extend(state.details);
                    }
                    None => reasoning = Some(state),
                }
            }
        }
        let mut message = ProviderMessage::assistant("done", Vec::new());
        message.chat_reasoning = reasoning;
        let prompts = build_chat_prompts(&adapter, &[message.clone()]);
        assert_eq!(prompts[0].thinking, "plan");
        assert_eq!(prompts[0].signature, "sig");
        let other = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6-fast", "key", None).unwrap();
        assert!(build_chat_prompts(&other, &[message])[0].signature.is_empty());
    }

    #[test]
    fn text_blocks_replace_content_instead_of_repeating_it() {
        let message = ProviderMessage::user("hello")
            .with_content_blocks(vec![super::super::ProviderContentBlock::text("hello")]);
        assert_eq!(message_text_and_images(&message).0, "hello");
    }

    #[test]
    fn parallel_tools_are_disabled_unless_the_catalog_allows_them() {
        let adapter = adapter();
        let disabled = |adapter: &DevinAdapter| {
            ProtoCursor::new(&adapter.build_pending(&[], &[], None, true).body)
                .fields()
                .iter()
                .any(|field| field.number == 11 && field.varint == 1)
        };
        assert!(disabled(&adapter));
        let entry = DevinCatalogEntry {
            id: "swe-1-6".into(),
            parallel_tool_calls: true,
            ..DevinCatalogEntry::default()
        };
        assert!(!disabled(&adapter.with_catalog_entry(&entry).unwrap()));
    }

    #[test]
    fn chat_delta_decodes_text_usage_stop() {
        let mut payload = Vec::new();
        proto_string_field(&mut payload, 3, "hello");
        proto_varint_field(&mut payload, 5, STOP_REASON_MAX_TOKENS);
        let mut usage = Vec::new();
        proto_varint_field(&mut usage, 2, 10);
        proto_varint_field(&mut usage, 3, 4);
        proto_message_field(&mut payload, 7, usage);
        let delta = decode_chat_delta(&payload);
        assert_eq!(delta.delta_text, "hello");
        assert_eq!(delta.stop_reason, STOP_REASON_MAX_TOKENS);
        assert!(delta.has_usage);
        assert_eq!(delta.input_tokens, 10);
        assert_eq!(delta.output_tokens, 4);
    }

    #[test]
    fn connect_proto_adapter_survives_compaction_limit_rewrites_and_finalization() {
        let adapter = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-2", "key", None).unwrap();
        let client =
            super::super::HttpProviderClient::new(adapter, std::time::Duration::from_secs(5))
                .unwrap();
        let messages = [
            ProviderMessage {
                role: "system".into(),
                ..ProviderMessage::user("Summarize the conversation.")
            },
            ProviderMessage::user("hello"),
        ];

        let compacted = client
            .prepare_compaction_messages(&messages, 4_096)
            .expect("compaction must not parse protobuf as JSON");
        assert!(!compacted.body().is_empty());
        assert!(!client.adapter().pending.lock().unwrap().is_empty());

        let raised = client
            .prepare_compaction_messages_raised(&messages, 16_384)
            .expect("raised compaction must not parse protobuf as JSON");
        assert!(!raised.body().is_empty());

        let recovered = client
            .with_recovery_output_limit(raised, 32_768)
            .expect("recovery output limit must pass protobuf through");
        let capped = client
            .with_output_limit_ceiling(recovered, 2_048)
            .expect("output ceiling must pass protobuf through");
        assert!(!capped.body().is_empty());

        client.adapter().pending.lock().unwrap().clear();
        let finalized = client
            .prepare_finalization_messages(&messages, &[], true)
            .expect("finalization must prepare protobuf request directly");
        assert!(!finalized.body().is_empty());
        assert!(!client.adapter().pending.lock().unwrap().is_empty());
    }

    #[test]
    fn concurrent_connect_prepares_and_parsers_are_isolated_per_request() {
        let adapter = std::sync::Arc::new(adapter());
        let req_a = adapter.prepare(&[ProviderMessage::user("first")], &[]);
        let req_b = adapter.prepare(&[ProviderMessage::user("second")], &[]);
        assert_ne!(req_a.connect_request_id, req_b.connect_request_id);
        assert_eq!(adapter.pending.lock().unwrap().len(), 2);

        let mut parser_a = adapter.new_connect_parser(&req_a).unwrap();
        let mut parser_b = adapter.new_connect_parser(&req_b).unwrap();

        let mut frame_a = Vec::new();
        proto_string_field(&mut frame_a, 3, "alpha");
        let mut frame_b = Vec::new();
        proto_string_field(&mut frame_b, 3, "beta");
        proto_message_field(&mut frame_b, 6, encode_tool_call("c2", "read", "{}"));

        let ev_a = parser_a.parse_frame(&frame_a, false).unwrap();
        let ev_b = parser_b.parse_frame(&frame_b, false).unwrap();
        assert!(ev_a.iter().any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "alpha")));
        assert!(!ev_a.iter().any(|e| matches!(e, ProviderEvent::ToolCallDelta { .. })));
        assert!(ev_b.iter().any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "beta")));
        let end_a = parser_a.parse_frame(b"", true).unwrap();
        let end_b = parser_b.parse_frame(b"", true).unwrap();
        assert!(matches!(end_a.last(), Some(ProviderEvent::Stopped { reason }) if reason == "stop"));
        assert!(matches!(end_b.last(), Some(ProviderEvent::Stopped { reason }) if reason == "tool_use"));
    }

    #[test]
    fn jwt_exp_parser_computes_bounded_ttl() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // base64url({"exp": now + 600})
        let header = "eyJhbGciOiJub25lIn0";
        let payload_json = serde_json::json!({ "exp": now + 600 }).to_string();
        let encoded_payload = {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let bytes = payload_json.as_bytes();
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0] as usize;
                let b1 = *chunk.get(1).unwrap_or(&0) as usize;
                let b2 = *chunk.get(2).unwrap_or(&0) as usize;
                out.push(TABLE[(b0 >> 2) & 0x3f] as char);
                out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
                if chunk.len() > 1 {
                    out.push(TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
                }
                if chunk.len() > 2 {
                    out.push(TABLE[b2 & 0x3f] as char);
                }
            }
            out
        };
        let jwt = format!("{header}.{encoded_payload}.sig");
        let ttl = jwt_cache_ttl(&jwt);
        assert!(ttl >= Duration::from_secs(500) && ttl <= Duration::from_secs(545));

        // Near-expiry token (<= 60s) must not be cached.
        let near = {
            let s = serde_json::json!({ "exp": now + 30 }).to_string();
            let mut out = String::new();
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            for chunk in s.as_bytes().chunks(3) {
                let b0 = chunk[0] as usize;
                let b1 = *chunk.get(1).unwrap_or(&0) as usize;
                let b2 = *chunk.get(2).unwrap_or(&0) as usize;
                out.push(TABLE[(b0 >> 2) & 0x3f] as char);
                out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
                if chunk.len() > 1 {
                    out.push(TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
                }
                if chunk.len() > 2 {
                    out.push(TABLE[b2 & 0x3f] as char);
                }
            }
            format!("{header}.{out}.sig")
        };
        assert_eq!(jwt_cache_ttl(&near), Duration::ZERO);
    }

    fn test_jwt(claims: Value) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in claims.to_string().as_bytes().chunks(3) {
            let b0 = chunk[0] as usize;
            let b1 = *chunk.get(1).unwrap_or(&0) as usize;
            let b2 = *chunk.get(2).unwrap_or(&0) as usize;
            out.push(TABLE[(b0 >> 2) & 0x3f] as char);
            out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
            }
            if chunk.len() > 2 {
                out.push(TABLE[b2 & 0x3f] as char);
            }
        }
        format!("eyJhbGciOiJub25lIn0.{out}.sig")
    }

    fn pending_for(cascade_id: &str, router_uid: &str, router_prompt: &[u8]) -> PendingChatBody {
        PendingChatBody {
            body: Vec::new(),
            chat_model_uid: router_uid.to_owned(),
            use_model_router: true,
            router_prompt: router_prompt.to_vec(),
            cascade_id: cascade_id.to_owned(),
            tools: Arc::from(Vec::new()),
            tools_fp: 0,
            history_bytes: 0,
            components: super::super::ProviderRequestComponents::default(),
            stable_prefixes: super::super::ProviderRequestFingerprints::default(),
            input_item_hashes: Vec::new(),
            body_digest: [0; 32],
            digest_ctx: DevinBodyDigestContext {
                system_sha256: [0; 32],
                tools_sha256: [0; 32],
                messages_sha256: [0; 32],
                max_output_tokens: 64_000,
                parallel_tool_calls: false,
                include_prompt_cache: false,
            },
        }
    }

    #[test]
    fn assignment_memo_reuses_same_router_input_until_the_jwt_expires() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let memo = AssignmentMemo::default();
        let scope_a = jwt_cache_key("https://devin.example", "key-a");
        let scope_b = jwt_cache_key("https://devin.example", "key-b");
        let pending = pending_for("cascade-1", "router-uid", b"prompt");
        let key = AssignmentMemo::key(&scope_a, &pending);
        let assignment = test_jwt(json!({ "exp": now + 600 }));
        memo.insert(key, "cascade-1", "claude-x", &assignment);
        assert_eq!(
            memo.get(&key),
            Some(("claude-x".to_owned(), assignment.clone())),
            "a continuation turn with the same router input reuses the assignment"
        );

        for other in [
            AssignmentMemo::key(&scope_a, &pending_for("cascade-1", "router-uid", b"next prompt")),
            AssignmentMemo::key(&scope_a, &pending_for("cascade-2", "router-uid", b"prompt")),
            AssignmentMemo::key(&scope_a, &pending_for("cascade-1", "other-uid", b"prompt")),
            AssignmentMemo::key(&scope_b, &pending),
        ] {
            assert_ne!(other, key);
            assert_eq!(memo.get(&other), None);
        }

        // Tokens without a readable or usable `exp` are never memoized.
        let other = AssignmentMemo::key(&scope_a, &pending_for("c", "u", b"p"));
        memo.insert(other, "c", "m", "not-a-jwt");
        memo.insert(other, "c", "m", &test_jwt(json!({ "sub": "x" })));
        memo.insert(other, "c", "m", &test_jwt(json!({ "exp": now + 30 })));
        assert_eq!(memo.get(&other), None);

        // An entry whose deadline passed is dropped on lookup.
        memo.lock().get_mut(&key).expect("entry").expires_at = Instant::now();
        assert_eq!(memo.get(&key), None);
        assert!(memo.lock().is_empty());
    }

    #[test]
    fn rejected_requests_and_streams_drop_memoized_assignments() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let assignment = test_jwt(json!({ "exp": now + 600 }));
        let scope = jwt_cache_key("https://devin.example", "devin-test-key");
        let key = AssignmentMemo::key(&scope, &pending_for("c", "u", b"p"));
        let adapter = DevinAdapter::new(
            "https://devin.example",
            DEVIN_DEFAULT_MODEL,
            "devin-test-key",
            None,
        )
        .expect("adapter");
        for status in [401, 403, 500] {
            adapter.assignments.insert(key, &adapter.cascade_id, "m", &assignment);
            adapter.on_http_error(status);
            assert_eq!(adapter.assignments.get(&key), None, "status {status}");
        }

        adapter.assignments.insert(key, &adapter.cascade_id, "m", &assignment);
        let mut parser = DevinConnectParser {
            model_id: DEVIN_DEFAULT_MODEL.to_owned(),
            cascade_id: adapter.cascade_id.clone(),
            jwt_key: jwt_cache_key(&adapter.endpoint, &adapter.api_key),
            persist_jwt_on_disk: false,
            response_cache_scope_id: None,
            reasoning_scope_fingerprint: 0,
            sensitive_values: Vec::new(),
            history_bytes: 0,
            state: DevinStreamState::default(),
            assignments: Arc::clone(&adapter.assignments),
            compressed_url: None,
        };
        let trailer = br#"{"error":{"code":"unauthenticated","message":"expired"}}"#;
        assert!(parser.parse_frame(trailer, true).is_err());
        assert_eq!(adapter.assignments.get(&key), None);

        // A clean trailer keeps the assignment for the next turn.
        adapter.assignments.insert(key, &adapter.cascade_id, "m", &assignment);
        let mut parser = DevinConnectParser {
            model_id: DEVIN_DEFAULT_MODEL.to_owned(),
            cascade_id: adapter.cascade_id.clone(),
            jwt_key: jwt_cache_key(&adapter.endpoint, &adapter.api_key),
            persist_jwt_on_disk: false,
            response_cache_scope_id: None,
            reasoning_scope_fingerprint: 0,
            sensitive_values: Vec::new(),
            history_bytes: 0,
            state: DevinStreamState::default(),
            assignments: Arc::clone(&adapter.assignments),
            compressed_url: None,
        };
        assert!(parser.parse_frame(b"{}", true).is_ok());
        assert!(adapter.assignments.get(&key).is_some());
    }

    #[test]
    fn chat_frame_matches_the_old_three_copy_framing() {
        let metadata = encode_cli_metadata("key", "user.jwt");
        let pending = b"\x0a\x03abc pending fields".to_vec();
        let tools = b"\x52\x02tt".to_vec();
        for assignment in ["", "assign.jwt"] {
            // The pre-change construction: body, then a second buffer framing it.
            let mut body = Vec::new();
            proto_len_field(&mut body, 1, &metadata);
            proto_string_field(&mut body, 21, "uid-1");
            if !assignment.is_empty() {
                proto_string_field(&mut body, 26, assignment);
            }
            body.extend_from_slice(&pending);
            body.extend_from_slice(&tools);
            let mut old = vec![0];
            old.extend_from_slice(&(body.len() as u32).to_be_bytes());
            old.extend_from_slice(&body);
            assert_eq!(frame_chat_message(&metadata, "uid-1", assignment, &pending, &tools), old);
        }
    }

    #[test]
    fn encoded_tools_are_memoized_per_tool_list_and_chat_uid() {
        let adapter = adapter();
        let tools = vec![json!({"name": "read", "description": "Read", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}})];
        let (shared, fp, _, _) = adapter.shared_tools(&tools);
        let (again, again_fp, _, _) = adapter.shared_tools(&tools);
        assert_eq!(fp, again_fp);
        assert!(Arc::ptr_eq(&shared, &again), "unchanged tools are shared, not cloned");
        let first = adapter.encoded_tools(&shared, fp, "uid-a");
        assert_eq!(*first, adapter.encode_tools(&tools, "uid-a"));
        assert!(Arc::ptr_eq(&first, &adapter.encoded_tools(&shared, fp, "uid-a")));
        // Another chat uid (Gemini scalarizes schemas) is its own entry.
        let gemini = adapter.encoded_tools(&shared, fp, "gemini-2.5-pro");
        assert_eq!(*gemini, adapter.encode_tools(&tools, "gemini-2.5-pro"));
        assert!(!Arc::ptr_eq(&first, &gemini));
        // Changed tools get a new fingerprint and encoding.
        let changed = vec![json!({"name": "write", "description": "Write", "input_schema": {"type": "object"}})];
        let (changed_shared, changed_fp, _, _) = adapter.shared_tools(&changed);
        assert_ne!(changed_fp, fp);
        assert!(!Arc::ptr_eq(&changed_shared, &shared));
        let encoded = adapter.encoded_tools(&changed_shared, changed_fp, "uid-a");
        assert_eq!(*encoded, adapter.encode_tools(&changed, "uid-a"));
        assert_ne!(encoded, first);
        // The memo stays bounded.
        for index in 0..(TOOLS_MEMO_ENCODINGS * 2) {
            adapter.encoded_tools(&shared, fp, &format!("uid-{index}"));
        }
        assert!(adapter.tools_memo.lock().unwrap().encoded.len() <= TOOLS_MEMO_ENCODINGS);
    }

    #[test]
    fn a_trailer_refusing_compression_marks_the_origin_and_is_retryable() {
        let adapter = adapter();
        let url = "https://devin-compression-refusal.test/exa.api_server_pb.ApiServerService/GetChatMessage";
        let refusal = br#"{"error":{"code":"unimplemented","message":"unknown compression \"gzip\""}}"#;
        let mut plain = DevinConnectParser {
            model_id: adapter.model_id.clone(),
            cascade_id: adapter.cascade_id.clone(),
            jwt_key: jwt_cache_key(&adapter.endpoint, &adapter.api_key),
            persist_jwt_on_disk: false,
            response_cache_scope_id: None,
            reasoning_scope_fingerprint: 0,
            sensitive_values: Vec::new(),
            history_bytes: 0,
            state: DevinStreamState::default(),
            assignments: Arc::clone(&adapter.assignments),
            compressed_url: None,
        };
        // Without a compressed request the trailer is an ordinary rejection.
        assert!(!matches!(
            plain.parse_frame(refusal, true),
            Err(ProviderError::TransientRemote { .. })
        ));
        assert!(!super::super::request_compression_rejected(url));
        let mut compressed = DevinConnectParser {
            compressed_url: Some(url.to_owned()),
            cascade_id: adapter.cascade_id.clone(),
            jwt_key: jwt_cache_key(&adapter.endpoint, &adapter.api_key),
            persist_jwt_on_disk: false,
            state: DevinStreamState::default(),
            assignments: Arc::clone(&adapter.assignments),
            sensitive_values: Vec::new(),
            model_id: adapter.model_id.clone(),
            response_cache_scope_id: None,
            reasoning_scope_fingerprint: 0,
            history_bytes: 0,
        };
        assert!(matches!(
            compressed.parse_frame(refusal, true),
            Err(ProviderError::TransientRemote { .. })
        ));
        assert!(super::super::request_compression_rejected(url));
        assert!(is_compression_refusal(refusal));
        assert!(!is_compression_refusal(br#"{"error":{"code":"unimplemented","message":"no such method"}}"#));
    }

    #[test]
    fn forked_conversation_keeps_its_own_cascade_and_prefix_cache() {
        let parent = adapter().with_system_prompt("sys");
        let fork = parent.fork_conversation().expect("devin forks conversations");
        assert_ne!(parent.cascade_id, fork.cascade_id);
        assert_eq!(fork.model_id, parent.model_id);
        assert_eq!(fork.system_prompt, parent.system_prompt);
        assert_eq!(fork.response_cache_scope_id, parent.response_cache_scope_id);

        let parent_turn = [ProviderMessage::user("parent question")];
        let fork_turn = [
            ProviderMessage::user("subagent task"),
            ProviderMessage::assistant("working", Vec::new()),
            ProviderMessage::user("go on"),
        ];
        let from_parent = parent.build_pending(&parent_turn, &[], None, true);
        let from_fork = fork.build_pending(&fork_turn, &[], None, true);
        assert_eq!(from_parent.cascade_id, parent.cascade_id);
        assert_eq!(from_fork.cascade_id, fork.cascade_id);

        // The subagent's turn left the parent's cached prefix alone.
        let prefix_len = |adapter: &DevinAdapter| {
            let cache = adapter.prompt_prefix_cache.lock().unwrap();
            (cache.cascade_id.clone(), cache.entries.len())
        };
        assert_eq!(prefix_len(&parent), (parent.cascade_id.clone(), 1));
        assert_eq!(prefix_len(&fork), (fork.cascade_id.clone(), 3));
    }

    #[test]
    fn incremental_prompt_prefix_cache_matches_full_encoding_and_history_bytes() {
        let adapter = adapter().with_session_id("sess-prefix-test");
        let m1 = ProviderMessage::user("hello");
        let m2 = ProviderMessage::assistant("hi there", Vec::new());
        let m3 = ProviderMessage::user("second question");
        let m4 = ProviderMessage::assistant("answer 2", Vec::new());
        let m5 = ProviderMessage::user("third question");

        let slice1 = [m1.clone(), m2.clone(), m3.clone()];
        let p1 = adapter.build_pending(&slice1, &[], None, true);
        let expected_prompts1 = build_chat_prompts(&adapter, &slice1);
        assert_eq!(p1.history_bytes, compactable_history_bytes(&slice1, &expected_prompts1));

        // Append two new messages: prefix of 3 must be reused verbatim.
        let slice2 = [m1.clone(), m2.clone(), m3.clone(), m4.clone(), m5.clone()];
        let p2 = adapter.build_pending(&slice2, &[], None, true);
        let expected_prompts2 = build_chat_prompts(&adapter, &slice2);
        assert_eq!(p2.history_bytes, compactable_history_bytes(&slice2, &expected_prompts2));
        // Fresh adapter with cold cache must encode identical field-3 messages.
        let cold = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6", "key", None)
            .unwrap()
            .with_session_id("sess-prefix-test");
        let p2_cold = cold.build_pending(&slice2, &[], None, true);
        let fields_cached: Vec<_> = ProtoCursor::new(&p2.body)
            .fields()
            .into_iter()
            .filter(|f| f.number == 3)
            .map(|f| f.bytes.to_vec())
            .collect();
        let fields_cold: Vec<_> = ProtoCursor::new(&p2_cold.body)
            .fields()
            .into_iter()
            .filter(|f| f.number == 3)
            .map(|f| f.bytes.to_vec())
            .collect();
        assert_eq!(fields_cached, fields_cold);

        // Mutating an earlier message invalidates from that index onward.
        let slice3 = [m1, ProviderMessage::assistant("edited", Vec::new()), m3];
        let p3 = adapter.build_pending(&slice3, &[], None, true);
        let p3_cold = cold.build_pending(&slice3, &[], None, true);
        let fields3_cached: Vec<_> = ProtoCursor::new(&p3.body)
            .fields()
            .into_iter()
            .filter(|f| f.number == 3)
            .map(|f| f.bytes.to_vec())
            .collect();
        let fields3_cold: Vec<_> = ProtoCursor::new(&p3_cold.body)
            .fields()
            .into_iter()
            .filter(|f| f.number == 3)
            .map(|f| f.bytes.to_vec())
            .collect();
        assert_eq!(fields3_cached, fields3_cold);
    }

    #[test]
    fn jwt_refresh_after_triggers_soft_refresh_before_expiry() {
        let now = Instant::now();
        let ttl = Duration::from_secs(600);
        let refresh_at = jwt_refresh_after(now, ttl);
        assert!(refresh_at < now + ttl);
        assert!(refresh_at >= now + Duration::from_secs(400));
    }

    #[test]
    fn compression_policy_enables_gzip_for_devin_by_default() {
        let devin_policy = super::super::RequestCompressionPolicy::from_env_for(ProviderKind::Devin);
        // Only assert default when the test environment does not override SLIM_REQUEST_COMPRESSION.
        if std::env::var_os("SLIM_REQUEST_COMPRESSION").is_none() {
            assert_eq!(
                devin_policy.codec_for("devin", DEVIN_DEFAULT_BASE_URL),
                Some(super::super::RequestCompression::Gzip)
            );
        }
    }

    #[test]
    fn parallel_tool_calls_assign_distinct_indices() {
        let adapter = adapter();
        let mut frame = Vec::new();
        proto_message_field(&mut frame, 6, encode_tool_call("call_a", "read", r#"{"path":"a.rs"}"#));
        proto_message_field(&mut frame, 6, encode_tool_call("call_b", "read", r#"{"path":"b.rs"}"#));
        let events = adapter.parse_connect_frame(&frame, false).unwrap();
        let indices: Vec<(Option<u32>, Option<String>)> = events
            .into_iter()
            .filter_map(|e| match e {
                ProviderEvent::ToolCallDelta { index, id, .. } => Some((index, id)),
                _ => None,
            })
            .collect();
        assert_eq!(
            indices,
            vec![
                (Some(0), Some("call_a".into())),
                (Some(1), Some("call_b".into())),
            ]
        );
    }

    #[test]
    fn prepared_response_cache_keys_distinguish_prompts_tools_and_tenants() {
        let a1 = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6", "key-a", Some("high"))
            .unwrap()
            .with_response_cache_scope_id(42);
        let a2 = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6", "key-a", Some("high"))
            .unwrap()
            .with_response_cache_scope_id(42);
        let other_key = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6", "key-b", Some("high"))
            .unwrap()
            .with_response_cache_scope_id(42);
        let other_effort =
            DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6", "key-a", Some("low"))
                .unwrap()
                .with_response_cache_scope_id(42);

        let msg_hello = [ProviderMessage::user("hello")];
        let msg_bye = [ProviderMessage::user("goodbye")];
        let tool = [json!({"name": "read", "input_schema": {"type": "object"}})];

        let req_hello_1 = a1
            .prepare_messages_request_with_tools_checked(&msg_hello, &[])
            .unwrap();
        let req_hello_2 = a2
            .prepare_messages_request_with_tools_checked(&msg_hello, &[])
            .unwrap();
        let req_bye = a1
            .prepare_messages_request_with_tools_checked(&msg_bye, &[])
            .unwrap();
        let req_tool = a1
            .prepare_messages_request_with_tools_checked(&msg_hello, &tool)
            .unwrap();
        let req_other_key = other_key
            .prepare_messages_request_with_tools_checked(&msg_hello, &[])
            .unwrap();
        let req_other_effort = other_effort
            .prepare_messages_request_with_tools_checked(&msg_hello, &[])
            .unwrap();

        assert_eq!(
            a1.cache_key_for_prepared(&req_hello_1),
            a2.cache_key_for_prepared(&req_hello_2),
            "identical logical Devin requests must share v4 cache key despite different cascade_id"
        );
        assert_ne!(
            a1.cache_key_for_prepared(&req_hello_1),
            a1.cache_key_for_prepared(&req_bye),
            "distinct Devin prompts must not collide on v4 cache key"
        );
        assert_ne!(
            a1.cache_key_for_prepared(&req_hello_1),
            a1.cache_key_for_prepared(&req_tool),
            "distinct Devin tool lists must not collide on v4 cache key"
        );
        assert_ne!(
            a1.cache_key_for_prepared(&req_hello_1),
            other_effort.cache_key_for_prepared(&req_other_effort),
            "distinct reasoning efforts must not collide on v4 cache key"
        );

        let v5_hello_1 = super::super::persistent_response_cache_key_v5(
            ProviderKind::Devin,
            a1.model(),
            &req_hello_1,
        );
        let v5_hello_2 = super::super::persistent_response_cache_key_v5(
            ProviderKind::Devin,
            a2.model(),
            &req_hello_2,
        );
        let v5_bye = super::super::persistent_response_cache_key_v5(
            ProviderKind::Devin,
            a1.model(),
            &req_bye,
        );
        let v5_other_key = super::super::persistent_response_cache_key_v5(
            ProviderKind::Devin,
            other_key.model(),
            &req_other_key,
        );
        assert_eq!(v5_hello_1, v5_hello_2);
        assert_ne!(v5_hello_1, v5_bye);
        assert_ne!(
            v5_hello_1, v5_other_key,
            "persistent v5 key must isolate distinct Devin API keys"
        );
        assert_eq!(req_hello_1.reasoning_effort.as_deref(), Some("high"));
    }

    #[test]
    fn router_prompt_ignores_trailing_developer_reminders_to_preserve_assignment_memo() {
        let adapter = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "adaptive", "key", None).unwrap();
        let base_msgs = vec![ProviderMessage::user("refactor parser.rs")];
        let mut dev = ProviderMessage::user("Budget reminder: keep output concise.");
        dev.role = "developer".into();
        let with_dev_nudge = vec![ProviderMessage::user("refactor parser.rs"), dev];
        let p1 = adapter.build_pending(&base_msgs, &[], None, true);
        let p2 = adapter.build_pending(&with_dev_nudge, &[], None, true);
        assert_eq!(
            p1.router_prompt, p2.router_prompt,
            "trailing runtime developer messages must not alter router_prompt or bust AssignmentMemo"
        );
        let scope = jwt_cache_key(DEVIN_DEFAULT_BASE_URL, "key");
        assert_eq!(
            AssignmentMemo::key(&scope, &p1),
            AssignmentMemo::key(&scope, &p2)
        );
    }

    #[test]
    fn persistent_jwt_disk_cache_skips_loopback_and_roundtrips_remote_entries() {
        assert!(should_persist_jwt_for_endpoint(DEVIN_DEFAULT_BASE_URL));
        assert!(!should_persist_jwt_for_endpoint("http://127.0.0.1:8080"));
        assert!(!should_persist_jwt_for_endpoint("https://127.0.0.1:8443"));
        assert!(!should_persist_jwt_for_endpoint("http://server.codeium.com"));

        let tmp = std::env::temp_dir().join(format!(
            "slim-devin-jwt-disk-{}-{}.json",
            std::process::id(),
            now_unix_secs()
        ));
        let key = jwt_cache_key(DEVIN_DEFAULT_BASE_URL, "test-key");
        let mut doc = PersistedDevinJwtFile {
            version: 1,
            entries: HashMap::new(),
        };
        doc.entries.insert(
            jwt_cache_key_hex(&key),
            PersistedDevinJwtEntry {
                user_jwt: "jwt-token".into(),
                base_url: "https://custom.codeium.com".into(),
                expires_at_unix: now_unix_secs() + 600,
            },
        );
        write_persisted_jwt_file(&tmp, &doc);
        let loaded = load_persisted_jwt_file(&tmp);
        let entry = loaded
            .entries
            .get(&jwt_cache_key_hex(&key))
            .expect("persisted JWT entry");
        assert_eq!(entry.user_jwt, "jwt-token");
        assert_eq!(entry.base_url, "https://custom.codeium.com");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn zero_arg_tool_call_closes_early_when_next_tool_call_starts() {
        let adapter = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-2-1", "key", None).unwrap();
        let mut frame1 = Vec::new();
        let mut tc1 = Vec::new();
        proto_string_field(&mut tc1, 1, "call-zero");
        proto_string_field(&mut tc1, 2, "list_jobs");
        proto_message_field(&mut frame1, 6, tc1);

        let mut frame2 = Vec::new();
        let mut tc2 = Vec::new();
        proto_string_field(&mut tc2, 1, "call-next");
        proto_string_field(&mut tc2, 2, "read");
        proto_string_field(&mut tc2, 3, "{\"path\":\"a.rs\"}");
        proto_message_field(&mut frame2, 6, tc2);

        let ev1 = adapter.parse_connect_frame(&frame1, false).unwrap();
        assert_eq!(ev1.len(), 1);
        let ev2 = adapter.parse_connect_frame(&frame2, false).unwrap();
        assert!(
            ev2.iter().any(|e| matches!(
                e,
                ProviderEvent::ToolCallDelta { id: Some(id), arguments, .. }
                if id == "call-zero" && arguments == "{}"
            )),
            "expected zero-arg tool call to emit '{{}}' before trailer, got {ev2:?}"
        );
    }

    #[test]
    fn first_user_message_places_shared_workspace_snapshot_first() {
        let adapter = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-2-1", "key", None).unwrap();
        let snap_body = format!(
            "Fix bug in router\n\nWorkspace paths observed before this turn:\n{}",
            "src/file.rs\n".repeat(40)
        );
        let prompts = build_chat_prompts(&adapter, &[ProviderMessage::user(snap_body)]);
        assert!(prompts[0]
            .prompt
            .starts_with("Workspace paths observed before this turn:"));
        assert!(prompts[0].prompt.ends_with("Fix bug in router"));

        let plain = build_chat_prompts(&adapter, &[ProviderMessage::user("plain hello")]);
        assert_eq!(plain[0].prompt, "plain hello");
    }

    #[test]
    fn l4_catalog_roundtrip_model_override_digest_and_blank_session_id() {
        // AG-11: encode/parse preserve request_model, effort_routes, parallel_tool_calls.
        let original = vec![DevinCatalogEntry {
            id: "claude-opus-4-7".into(),
            name: "Claude Opus 4.7".into(),
            context_window: 200_000,
            max_output_tokens: 64_000,
            accepts_images: true,
            model_router: false,
            default: true,
            request_model: Some("opus-4-7-default".into()),
            effort_routes: vec![("low".into(), "opus-low".into()), ("high".into(), "opus-high".into())],
            parallel_tool_calls: true,
        }];
        let json = encode_devin_models_json(&original);
        let decoded = parse_devin_models_json(&json).unwrap();
        assert_eq!(decoded, original);

        // AG-10: with_model_override recomputes request.body_digest.
        let adapter = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "claude-opus-4-6", "key", None).unwrap();
        let cold_fast = DevinAdapter::new(DEVIN_DEFAULT_BASE_URL, "swe-1-6-fast", "key", None)
            .unwrap()
            .with_max_output_tokens(adapter.max_output_tokens);
        let msgs = [ProviderMessage::user("hello")];
        let base_req = adapter.prepare_compaction_request_checked(&msgs).unwrap();
        let old_digest = base_req.body_digest;
        let overridden = adapter.with_model_override(base_req, "swe-1-6-fast");
        assert_ne!(overridden.body_digest, old_digest);
        let cold_req = cold_fast.prepare_compaction_request_checked(&msgs).unwrap();
        assert_eq!(overridden.body_digest, cold_req.body_digest);

        // AG-13: blank/whitespace with_session_id does not overwrite cascade_id.
        let original_cascade = adapter.cascade_id.clone();
        let kept = adapter.with_session_id("   \t\n  ");
        assert_eq!(kept.cascade_id, original_cascade);

        // AG-9: trimmed credentials and user_jwt are included in sensitive values.
        let secrets = sensitive_values_for("  secret-key  ", Some("jwt.part.sig"));
        assert!(secrets.contains(&"secret-key".to_owned()));
        assert!(secrets.contains(&"jwt.part.sig".to_owned()));
    }

    #[test]
    fn ag5_stale_generation_does_not_overwrite_disk_jwt() {
        let dir = std::env::temp_dir().join(format!(
            "slim-devin-jwt-gen-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("devin-jwt-cache.json");
        let empty_path = dir.join("empty-devin-jwt-cache.json");

        let key = [0x5au8; 32];
        let old_gen = bump_jwt_gen(&key);
        let new_gen = bump_jwt_gen(&key);
        assert_ne!(current_jwt_gen(&key), Some(old_gen));

        persist_jwt_to_disk_gen_at(
            &path,
            &key,
            new_gen,
            "fresh-jwt",
            "https://devin.invalid",
            Duration::from_secs(60),
        );
        // Should be a no-op because old_gen is stale (`current_jwt_gen != old_gen`).
        persist_jwt_to_disk_gen_at(
            &path,
            &key,
            old_gen,
            "stale-jwt",
            "https://devin.invalid",
            Duration::from_secs(60),
        );
        persist_jwt_to_disk_gen_at(
            &empty_path,
            &key,
            old_gen,
            "stale-jwt",
            "https://devin.invalid",
            Duration::from_secs(60),
        );

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("fresh-jwt"), "{on_disk}");
        assert!(!on_disk.contains("stale-jwt"), "{on_disk}");
        assert!(
            !empty_path.exists(),
            "stale generation write must not create cache file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ag12_jwt_inflight_broadcasts_failure_without_cascade() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts_srv.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy")
                        .await;
                });
            }
        });
        let endpoint = format!("http://{addr}");
        let adapter = DevinAdapter::new(&endpoint, "swe-2-1", "ag12-key", None).unwrap();
        let client = reqwest::Client::new();
        let (r1, r2, r3) = tokio::join!(
            adapter.resolve_user_jwt(&client, true, false),
            adapter.resolve_user_jwt(&client, true, false),
            adapter.resolve_user_jwt(&client, true, false),
        );
        assert!(r1.is_err() && r2.is_err() && r3.is_err());
        server.abort();
        drop(client);
        assert_eq!(
            accepts.load(Ordering::Relaxed),
            1,
            "coalesced waiters must share single failure"
        );
    }
}
