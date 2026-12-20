//! Shared helpers for ACP subprocess providers (`agy acp`, `qodercli --acp`).

use std::borrow::Borrow;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin};
use tokio::sync::{mpsc, oneshot};

use super::{
    normalized_blocks_for_request, NormalizedContentBlock, PreparedProviderRequest,
    ProviderContentBlock, ProviderError, ProviderMessage, ProviderRequestComponents,
};

pub(super) const STDERR_TAIL_CAP: usize = 4 * 1024;

#[derive(Clone)]
pub(crate) struct PendingAcpPayload<T> {
    pub(crate) model: String,
    pub(crate) effort: Option<String>,
    pub(crate) system_prompt: String,
    pub(crate) messages: Vec<Arc<Value>>,
    pub(crate) message_ids: Vec<u64>,
    pub(crate) tools: Arc<Vec<T>>,
    pub(crate) tools_key: String,
    pub(crate) ephemeral: bool,
}

pub(crate) struct CachedAcpMessage {
    pub(crate) fp: u64,
    pub(crate) msg_id: u64,
    pub(crate) value: Arc<Value>,
    /// 0 = system/developer, 1 = tool, 2 = history (user/assistant).
    pub(crate) bucket: u8,
    pub(crate) estimated_bytes: u64,
}

/// The adapter's key into its backend's live ACP session pool.
pub(super) struct SessionLease {
    pub(super) account_key: String,
    pub(super) session_key: String,
    /// Whether the key is this adapter's alone, so its ACP session ends with it.
    pub(super) owned: bool,
    on_drop: fn(&str, &str),
}

impl SessionLease {
    pub(super) fn new(
        account_key: String,
        session_key: String,
        on_drop: fn(&str, &str),
    ) -> Self {
        Self {
            account_key,
            session_key,
            owned: true,
            on_drop,
        }
    }

    pub(super) fn bind_shared(&mut self, session_key: String) {
        if !session_key.trim().is_empty() {
            self.session_key = session_key;
            self.owned = false;
        }
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        if self.owned {
            (self.on_drop)(&self.account_key, &self.session_key);
        }
    }
}

/// Runs `on_drop` if the guard is dropped before [`Self::disarm`] is called
/// (for example, to cancel an in-flight ACP prompt on interruption).
pub(super) struct CancelOnDrop<F: FnOnce()> {
    on_drop: Option<F>,
}

impl<F: FnOnce()> CancelOnDrop<F> {
    pub(super) fn new(on_drop: F) -> Self {
        Self {
            on_drop: Some(on_drop),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.on_drop = None;
    }
}

impl<F: FnOnce()> Drop for CancelOnDrop<F> {
    fn drop(&mut self) {
        if let Some(f) = self.on_drop.take() {
            f();
        }
    }
}

/// Tracks per-key background prewarm cooldowns and allows releasing a key on
/// transient failure so the next turn is not blocked for the full cooldown.
pub(super) struct PrewarmCooldownMap {
    map: Mutex<HashMap<String, Instant>>,
    cooldown: Duration,
}

impl PrewarmCooldownMap {
    pub(super) fn new(cooldown: Duration) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            cooldown,
        }
    }

    pub(super) fn try_claim(&self, key: String) -> bool {
        let now = Instant::now();
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 128 {
            let cooldown = self.cooldown;
            map.retain(|_, last| now.saturating_duration_since(*last) < cooldown);
        }
        if map
            .get(&key)
            .is_some_and(|last| now.saturating_duration_since(*last) < self.cooldown)
        {
            return false;
        }
        map.insert(key, now);
        true
    }

    pub(super) fn release(&self, key: &str) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(key);
    }

    pub(super) fn clear(&self) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        map.clear();
    }
}

/// Checks whether `path` is a regular executable file on disk.
pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Formats `bytes` as lowercase hexadecimal.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Spawns a background task that retains the last [`STDERR_TAIL_CAP`] bytes of
/// a subprocess's stderr stream in a UTF-8-safe ring buffer.
pub(super) fn spawn_stderr_tail(
    stderr: ChildStderr,
) -> (Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
    let tail = Arc::new(Mutex::new(String::new()));
    let reader_tail = Arc::clone(&tail);
    let task = tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut chunk = String::new();
        loop {
            chunk.clear();
            match reader.read_line(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let mut g = reader_tail.lock().unwrap_or_else(|e| e.into_inner());
                    g.push_str(&chunk);
                    if g.len() > STDERR_TAIL_CAP {
                        let cut = g.ceil_char_boundary(g.len() - STDERR_TAIL_CAP);
                        g.drain(..cut);
                    }
                }
            }
        }
    });
    (tail, task)
}

pub(super) fn append_stderr_tail(msg: String, tail: &Mutex<String>) -> String {
    let text = tail.lock().unwrap_or_else(|e| e.into_inner()).trim().to_owned();
    if text.is_empty() {
        msg
    } else {
        format!("{msg} (stderr: {text})")
    }
}

/// Whether `messages` is `delivered` plus at least one newer message.
pub(super) fn extends(messages: &[u64], delivered: &[u64]) -> bool {
    messages.len() > delivered.len() && messages.starts_with(delivered)
}

pub(super) fn trailing_tool_messages<T: Borrow<Value>>(
    messages: &[T],
) -> impl Iterator<Item = &Value> {
    messages
        .iter()
        .map(Borrow::borrow)
        .rev()
        .take_while(|m| {
            matches!(
                m.get("role").and_then(Value::as_str),
                Some("tool" | "developer")
            )
        })
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
}

pub(super) fn collect_trailing_developer_notes(
    messages: &[Arc<Value>],
    already_delivered: usize,
) -> Vec<String> {
    let mut notes = Vec::new();
    for (idx, msg) in messages.iter().enumerate().rev() {
        let role = msg.get("role").and_then(Value::as_str);
        if !matches!(role, Some("tool" | "developer")) {
            break;
        }
        if idx >= already_delivered && role == Some("developer") {
            if let Some(text) = msg.get("content").and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    notes.push(trimmed.to_owned());
                }
            }
        }
    }
    notes.reverse();
    notes
}

pub(crate) fn extract_message_images(msg: &Value) -> Vec<(String, String)> {
    let Some(items) = msg.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let media_type = item.get("media_type").and_then(Value::as_str)?;
            let data = item.get("data").and_then(Value::as_str)?;
            Some((media_type.to_owned(), data.to_owned()))
        })
        .collect()
}

/// Whether `messages` end with results for tool calls parked in `parked`.
pub(super) fn has_parked_results<T>(
    parked: &HashMap<String, T>,
    messages: &[Arc<Value>],
) -> bool {
    trailing_tool_messages(messages)
        .filter_map(|m| m.get("tool_call_id").and_then(Value::as_str))
        .any(|id| parked.contains_key(id))
}

/// Delivers trailing tool results (and developer notes) to parked tool call
/// channels, then answers any remaining unmatched parked calls as skipped.
pub(super) fn deliver_parked_results<T>(
    parked: &mut HashMap<String, oneshot::Sender<T>>,
    messages: &[Arc<Value>],
    dev_notes: &[String],
    include_images: bool,
    make_output: impl Fn(String, Vec<(String, String)>) -> T,
    make_skipped: impl Fn() -> T,
) {
    let mut deliveries: Vec<(oneshot::Sender<T>, String, Vec<(String, String)>)> = Vec::new();
    for msg in trailing_tool_messages(messages) {
        let Some(id) = msg.get("tool_call_id").and_then(Value::as_str) else {
            continue;
        };
        if let Some(reply) = parked.remove(id) {
            let content = msg
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let images = if include_images {
                extract_message_images(msg)
            } else {
                Vec::new()
            };
            deliveries.push((reply, content, images));
        }
    }
    if !dev_notes.is_empty() {
        if let Some((_, content, _)) = deliveries.last_mut() {
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            content.push_str("[developer]\n");
            content.push_str(&dev_notes.join("\n\n"));
        }
    }
    for (reply, content, images) in deliveries {
        let _ = reply.send(make_output(content, images));
    }
    skip_parked_calls(parked, make_skipped);
}

/// Answers parked calls that received no result from the runtime.
pub(super) fn skip_parked_calls<T>(
    parked: &mut HashMap<String, oneshot::Sender<T>>,
    make_skipped: impl Fn() -> T,
) {
    for (_, reply) in parked.drain() {
        let _ = reply.send(make_skipped());
    }
}

pub(crate) fn extract_config_current_value(payload: &Value, config_id: &str) -> Option<String> {
    let options = payload.get("configOptions")?.as_array()?;
    let opt = options
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(config_id))?;
    opt.get("currentValue")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) fn extract_config_option_values(
    payload: &Value,
    config_id: &str,
) -> Option<Vec<String>> {
    let options = payload.get("configOptions")?.as_array()?;
    let opt = options
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(config_id))?;
    let mut values = Vec::new();
    if let Some(arr) = opt.get("options").and_then(Value::as_array) {
        for item in arr {
            if let Some(v) = item.get("value").and_then(Value::as_str) {
                values.push(v.to_owned());
            } else if let Some(group) = item.get("options").and_then(Value::as_array) {
                for sub in group {
                    if let Some(v) = sub.get("value").and_then(Value::as_str) {
                        values.push(v.to_owned());
                    }
                }
            }
        }
    }
    (!values.is_empty()).then_some(values)
}

pub(crate) fn acp_effort_rank(effort: &str) -> Option<u8> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "low" => Some(0),
        "medium" => Some(1),
        "high" => Some(2),
        "xhigh" | "max" => Some(3),
        _ => None,
    }
}

pub(crate) fn message_id_from_value(message: &Value) -> u64 {
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("user");
    let field = |name| message.get(name).and_then(Value::as_str);
    let mut hasher = DefaultHasher::new();
    role.hash(&mut hasher);
    field("tool_call_id").hash(&mut hasher);
    if !matches!(role, "tool" | "assistant") {
        field("content").hash(&mut hasher);
    }
    hasher.finish()
}

/// Identity of each message, for telling whether an ACP session still
/// reflects Slim's history. Tool and assistant bodies are left out because the
/// runtime rewrites old ones in place while the ACP process keeps originals.
pub(crate) fn message_ids<T: Borrow<Value>>(messages: &[T]) -> Vec<u64> {
    messages
        .iter()
        .map(|message| message_id_from_value(message.borrow()))
        .collect()
}

pub(crate) fn acp_message_fingerprint(m: &ProviderMessage) -> u64 {
    let mut h = DefaultHasher::new();
    m.role.hash(&mut h);
    m.content.hash(&mut h);
    m.name.hash(&mut h);
    m.tool_call_id.hash(&mut h);
    m.content_blocks.len().hash(&mut h);
    for block in &m.content_blocks {
        match block {
            ProviderContentBlock::Text(t) => {
                1u8.hash(&mut h);
                t.hash(&mut h);
            }
            ProviderContentBlock::Image { media_type, data } => {
                2u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            ProviderContentBlock::Audio { media_type, data } => {
                3u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            ProviderContentBlock::File { media_type, data } => {
                4u8.hash(&mut h);
                media_type.hash(&mut h);
                data.hash(&mut h);
            }
            ProviderContentBlock::Unsupported { kind } => {
                5u8.hash(&mut h);
                kind.hash(&mut h);
            }
        }
    }
    h.finish()
}

pub(crate) fn add_acp_component_bytes(
    components: &mut ProviderRequestComponents,
    bucket: u8,
    bytes: u64,
) {
    match bucket {
        0 => components.system_bytes = components.system_bytes.saturating_add(bytes),
        1 => components.tool_result_bytes = components.tool_result_bytes.saturating_add(bytes),
        _ => components.history_bytes = components.history_bytes.saturating_add(bytes),
    }
}

pub(crate) fn build_cached_acp_message(m: &ProviderMessage, fp: u64) -> CachedAcpMessage {
    let bucket = match m.role.as_str() {
        "system" | "developer" => 0,
        "tool" => 1,
        _ => 2,
    };
    let mut extra_bytes = m
        .name
        .as_ref()
        .map_or(0, String::len)
        .saturating_add(m.tool_call_id.as_ref().map_or(0, String::len))
        .saturating_add(m.role.len())
        .saturating_add(32);
    for block in &m.content_blocks {
        match block {
            ProviderContentBlock::Text(t) => extra_bytes = extra_bytes.saturating_add(t.len()),
            ProviderContentBlock::Image { data, .. }
            | ProviderContentBlock::Audio { data, .. }
            | ProviderContentBlock::File { data, .. } => {
                extra_bytes = extra_bytes.saturating_add(data.len());
            }
            ProviderContentBlock::Unsupported { kind } => {
                extra_bytes = extra_bytes.saturating_add(kind.len());
            }
        }
    }
    let estimated_bytes = (m.content.len().saturating_add(extra_bytes)) as u64;
    let value = serialize_acp_message(m);
    let msg_id = message_id_from_value(&value);
    CachedAcpMessage {
        fp,
        msg_id,
        value: Arc::new(value),
        bucket,
        estimated_bytes,
    }
}

pub(crate) fn serialize_acp_message(m: &ProviderMessage) -> Value {
    let mut images = Vec::new();
    let text = if m.content_blocks.is_empty() {
        m.content.clone()
    } else {
        let mut buf = String::new();
        if !m.content.is_empty() {
            buf.push_str(&m.content);
        }
        for block in normalized_blocks_for_request(&m.content_blocks) {
            match block {
                NormalizedContentBlock::Text(t) => {
                    if !buf.is_empty() && !t.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&t);
                }
                NormalizedContentBlock::Image { media_type, data } => {
                    images.push(json!({
                        "media_type": media_type,
                        "data": data,
                    }));
                }
                NormalizedContentBlock::Audio { media_type, .. } => {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&format!("[audio {media_type} omitted]"));
                }
                NormalizedContentBlock::File { media_type, .. } => {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&format!("[file {media_type} omitted]"));
                }
                NormalizedContentBlock::Placeholder { kind } => {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(&format!("[{kind} content unavailable offline]"));
                }
            }
        }
        if buf.is_empty() {
            m.content.clone()
        } else {
            buf
        }
    };
    let mut obj = json!({
        "role": m.role,
        "content": text,
        "name": m.name,
        "tool_call_id": m.tool_call_id,
    });
    if !images.is_empty() {
        obj["images"] = Value::Array(images);
    }
    obj
}

pub(crate) fn serialize_acp_messages(messages: &[ProviderMessage]) -> Vec<Value> {
    messages.iter().map(serialize_acp_message).collect()
}

pub(super) fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

pub(super) fn transport_error(message: String) -> ProviderError {
    ProviderError::Transport {
        safe_to_retry: false,
        message,
    }
}

pub(super) fn keep_pending_for_retry(result: &Result<bool, ProviderError>) -> bool {
    result
        .as_ref()
        .is_err_and(ProviderError::is_recoverable_for_retry)
}

pub(super) fn contains_status_code(lower: &str, code: &str) -> bool {
    let bytes = lower.as_bytes();
    let needle = code.as_bytes();
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find(code) {
        let start = offset + pos;
        let end = start + needle.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

pub(super) fn is_auth_error_message(lower: &str) -> bool {
    lower.contains("authentication required")
        || lower.contains("unauthenticated")
        || lower.contains("not logged in")
        || lower.contains("unauthorized")
        || lower.contains("invalid token")
        || lower.contains("token expired")
        || lower.contains("sign in again")
        || lower.contains("re-authenticate")
        || contains_status_code(lower, "401")
}

/// Classifies ACP setup errors (`stage_async`, `attach`, `open`, `configure_session`,
/// `session/prompt` enqueue) into permanent vs transient `ProviderError` variants.
pub(super) fn classify_acp_setup_error(provider_label: &str, message: String) -> ProviderError {
    let lower = message.to_ascii_lowercase();
    if is_auth_error_message(&lower) {
        return ProviderError::Http {
            status: 401,
            retry_after: None,
            message,
        };
    }
    let is_credit_exhausted = lower.contains("credit balance")
        || lower.contains("out of credits")
        || lower.contains("insufficient credit")
        || lower.contains("credit exhausted")
        || lower.contains("credits exhausted")
        || lower.contains("credit");
    if is_credit_exhausted && (lower.contains("exhaust") || lower.contains("insufficient") || lower.contains("out of") || lower.contains("balance") || lower.contains("limit")) {
        return ProviderError::quota_exhausted(Some(402), format!("{provider_label} quota exhausted: {}", message.trim()));
    }
    let is_quota_exhausted = lower.contains("resource_exhausted")
        || lower.contains("quota reached")
        || lower.contains("quota exceeded")
        || lower.contains("exhausted your capacity")
        || lower.contains("terminalquotaerror")
        || lower.contains("insufficient quota")
        || lower.contains("quota exhausted");
    if is_quota_exhausted {
        return ProviderError::quota_exhausted(Some(429), format!("{provider_label} quota exhausted: {}", message.trim()));
    }
    if lower.contains("rate limit")
        || lower.contains("too many requests")
        || contains_status_code(&lower, "429")
    {
        return ProviderError::Http {
            status: 429,
            retry_after: None,
            message,
        };
    }
    let is_permanent = lower.contains("slim_agy_path")
        || lower.contains("slim_qoder_cli_path")
        || lower.contains("binary not found")
        || lower.contains("not found in path")
        || lower.contains("no such file")
        || lower.contains("not executable")
        || lower.contains("permission denied")
        || lower.contains("requires `nc`")
        || lower.contains("netcat")
        || lower.contains("sha-512")
        || lower.contains("checksum")
        || lower.contains("no release for")
        || lower.contains("unsupported")
        || lower.contains("malformed")
        || lower.contains("invalid json")
        || lower.contains("did not reference google")
        || lower.contains("credential")
        || lower.contains("unknown model")
        || lower.contains("invalid model")
        || lower.contains("model not found")
        || lower.contains("model is not")
        || lower.contains("rejected model")
        || lower.contains("no session id")
        || lower.contains("omitted sessionid")
        || lower.contains("invalid argument")
        || lower.contains("not found")
        || lower.contains("cannot find");
    if is_permanent {
        return ProviderError::InvalidResponse { message };
    }
    let is_transient = lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("temporarily unavailable")
        || lower.contains("exited unexpectedly")
        || lower.contains("exited during")
        || lower.contains("subprocess exited")
        || lower.contains("stdin closed")
        || lower.contains("closed before answering")
        || lower.contains("manifest request failed")
        || lower.contains("download failed")
        || lower.contains("download body failed")
        || lower.contains("eagain")
        || lower.contains("eintr")
        || lower.contains("failed to spawn");
    ProviderError::Transport {
        safe_to_retry: is_transient,
        message,
    }
}

/// Maps an ACP `session/prompt` `stopReason` into Slim's canonical stop token
/// (or an explicit error for `cancelled`, missing, or unsupported reasons).
pub(super) fn map_acp_stop_reason(
    provider_label: &str,
    result: &Value,
) -> Result<String, ProviderError> {
    let Some(raw) = result
        .get("stopReason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(ProviderError::InvalidResponse {
            message: format!("{provider_label} returned no stopReason"),
        });
    };
    let normalized = raw.to_ascii_lowercase();
    match normalized.as_str() {
        "cancelled" | "canceled" => Err(ProviderError::Cancelled),
        "end_turn" | "stop" | "stop_sequence" | "completed" | "complete" => Ok("stop".to_owned()),
        "tool_use" | "tool_calls" => Ok("tool_use".to_owned()),
        "max_tokens" | "length" | "incomplete" => Ok("max_tokens".to_owned()),
        "refusal" => Ok("refusal".to_owned()),
        "content_filter" | "safety" => Ok("content_filter".to_owned()),
        "model_context_window_exceeded" => Ok("model_context_window_exceeded".to_owned()),
        other
            if other.contains("max_tokens")
                || other.contains("max_output_tokens")
                || other.contains("max_completion_tokens")
                || other.contains("truncat") =>
        {
            Ok("max_tokens".to_owned())
        }
        other if other.contains("filter") => Ok("content_filter".to_owned()),
        other => Err(ProviderError::InvalidResponse {
            message: format!("{provider_label} returned unsupported stopReason: {other}"),
        }),
    }
}

pub(super) async fn write_loop(mut stdin: ChildStdin, mut outbox: mpsc::UnboundedReceiver<String>) {
    while let Some(line) = outbox.recv().await {
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
}

pub(super) fn response_result(message: &mut Value, default_error: &str) -> Result<Value, String> {
    if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
        return Err(error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(default_error)
            .to_owned());
    }
    Ok(message
        .get_mut("result")
        .map(Value::take)
        .unwrap_or(Value::Null))
}

pub(super) fn server_request_reply_line(payload: Value) -> String {
    let mut line = payload.to_string();
    line.push('\n');
    line
}

pub(super) fn permission_cancelled_reply(id: &Value) -> String {
    server_request_reply_line(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "outcome": { "outcome": "cancelled" } },
    }))
}

pub(super) fn unsupported_method_reply(id: &Value, message: String) -> String {
    server_request_reply_line(json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": -32601, "message": message },
    }))
}

/// A wire body no other request has, in this run or an earlier one. The
/// response cache keys on it, and a live ACP session's reply belongs to one
/// turn only.
pub(super) fn unique_wire_body(prefix: &str, request_id: u64) -> Vec<u8> {
    static RUN_STARTED_NANOS: OnceLock<u128> = OnceLock::new();
    let run = RUN_STARTED_NANOS.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    });
    format!("{prefix}-{}-{run}-{request_id}", std::process::id()).into_bytes()
}

pub(super) fn apply_model_override<T>(
    pending: &Mutex<HashMap<u64, PendingAcpPayload<T>>>,
    request: PreparedProviderRequest,
    current_model: &str,
    model: &str,
) -> PreparedProviderRequest {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed == current_model {
        return request;
    }
    if let Some(id) = request.connect_request_id {
        if let Ok(mut pending) = pending.lock() {
            if let Some(payload) = pending.get_mut(&id) {
                payload.model = trimmed.to_owned();
            }
        }
    }
    request
}

pub(super) fn apply_adaptive_reasoning_effort<T>(
    pending: &Mutex<HashMap<u64, PendingAcpPayload<T>>>,
    request: PreparedProviderRequest,
    effort: &str,
) -> PreparedProviderRequest {
    let Some(target_rank) = acp_effort_rank(effort) else {
        return request;
    };
    let Some(id) = request.connect_request_id else {
        return request;
    };
    let mut lowered = false;
    if let Ok(mut pending) = pending.lock() {
        if let Some(payload) = pending.get_mut(&id) {
            let current_rank = payload
                .effort
                .as_deref()
                .and_then(acp_effort_rank)
                .unwrap_or(2);
            if target_rank < current_rank {
                payload.effort = Some(effort.to_owned());
                lowered = true;
            }
        }
    }
    if lowered {
        request.with_reasoning_effort(Some(effort.to_owned()))
    } else {
        request
    }
}
