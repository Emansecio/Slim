//! Antigravity CLI (`agy acp`) provider adapter: keeps 100% of Slim's harness
//! (tools, Code Mode, permissions, compaction, subagents) while delegating
//! authenticated inference to Google's official `agy` binary over ACP.

pub mod binary;
pub mod credentials;
pub mod host;
pub mod mcp_bridge;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use binary::{agy_gemini_dir, agy_platform_key, agy_root_dir, resolve_agy_binary};
pub use credentials::{
    agy_authorization_code, agy_credential_env, agy_credential_key, agy_credential_version,
    export_agy_credentials, parse_agy_stored_credentials, refresh_agy_credentials,
    stage_agy_credentials, AgyAuthUrlParser, AgyCredential, AGY_OAUTH_CLIENT_ID,
};
pub use host::{
    agy_model_value, prewarm_antigravity_host, probe_antigravity_models, quota_notice_error,
};
pub use mcp_bridge::McpToolDefinition;

use super::{
    HttpRequest, PreparedProviderRequest, ProviderAdapter, ProviderCapabilities, ProviderConfig,
    ProviderError, ProviderEvent, ProviderKind, ProviderMessage, StreamWire,
};

pub const ANTIGRAVITY_DEFAULT_BASE_URL: &str = "acp://antigravity-cli";
pub const ANTIGRAVITY_DEFAULT_MODEL: &str = "gemini-4-carbon";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AntigravityModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: &'static [&'static str],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AntigravityCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: Vec<String>,
}

const ANTIGRAVITY_MODELS: &[AntigravityModel] = &[
    AntigravityModel {
        id: "gemini-4-carbon",
        display_name: "Gemini 4 Carbon",
        context_window: 1_000_000,
        max_output_tokens: 65_536,
        reasoning_levels: &["low", "medium", "high", "xhigh"],
    },
    AntigravityModel {
        id: "gemini-4-neon",
        display_name: "Gemini 4 Neon",
        context_window: 1_000_000,
        max_output_tokens: 65_536,
        reasoning_levels: &["low", "medium", "high", "xhigh"],
    },
    AntigravityModel {
        id: "gemini-3.8-flash",
        display_name: "Gemini 3.8 Flash",
        context_window: 1_000_000,
        max_output_tokens: 65_536,
        reasoning_levels: &["low", "medium", "high"],
    },
    AntigravityModel {
        id: "claude-opus-4-6",
        display_name: "Claude Opus 4.6 (Antigravity)",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &["low", "medium", "high"],
    },
    AntigravityModel {
        id: "claude-sonnet-4-6",
        display_name: "Claude Sonnet 4.6 (Antigravity)",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &["low", "medium", "high"],
    },
];

pub fn antigravity_models() -> &'static [AntigravityModel] {
    ANTIGRAVITY_MODELS
}

pub fn antigravity_model(id: &str) -> Option<&'static AntigravityModel> {
    ANTIGRAVITY_MODELS.iter().find(|m| m.id == id)
}

pub fn is_antigravity_model_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.contains(char::is_whitespace)
}

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

struct PendingAcpPayload {
    body_hash: u64,
    model: String,
    effort: Option<String>,
    system_prompt: String,
    messages: Vec<Value>,
    tools: Vec<McpToolDefinition>,
}

pub struct AntigravityCliAdapter {
    config: ProviderConfig,
    credential: AgyCredential,
    cwd: PathBuf,
    session_key: String,
    pending: Mutex<Option<PendingAcpPayload>>,
}

impl AntigravityCliAdapter {
    pub fn new(config: ProviderConfig, credential: AgyCredential, cwd: PathBuf) -> Self {
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let session_key = format!("slim-{}-{seq}", std::process::id());
        Self {
            config,
            credential,
            cwd,
            session_key,
            pending: Mutex::new(None),
        }
    }

    /// Binds this adapter to a persistent Slim session ID so concurrent tabs
    /// and subagents never collide on the same `agy acp` slot.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        let id = session_id.into();
        if !id.trim().is_empty() {
            self.session_key = id;
        }
        self
    }

    pub fn session_key(&self) -> &str {
        &self.session_key
    }

    pub fn with_response_cache_scope_id(mut self, scope_id: u64) -> Self {
        self.config = self.config.with_response_cache_scope_id(scope_id);
        self
    }

    /// Parses a structured JSON `api_key` carrying `AgyCredential` (or falls
    /// back to treating the raw string as an access token).
    pub fn credential_from_api_key(api_key: &str) -> Result<AgyCredential, String> {
        let trimmed = api_key.trim();
        if trimmed.starts_with('{') {
            serde_json::from_str::<AgyCredential>(trimmed)
                .map_err(|e| format!("Invalid Antigravity CLI credential JSON: {e}"))
        } else if !trimmed.is_empty() {
            Ok(AgyCredential {
                access: trimmed.to_owned(),
                refresh: String::new(),
                expires_ms: u64::MAX / 2,
                email: None,
                account_id: None,
            })
        } else {
            Err("Antigravity CLI requires sign-in. Run /login antigravity-cli.".into())
        }
    }
}

impl ProviderAdapter for AntigravityCliAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::AntigravityCli
    }

    fn wire_kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
    }

    fn stream_wire(&self) -> StreamWire {
        StreamWire::Acp
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn system_prompt_for_budget(&self) -> Option<&str> {
        Some(
            self.config
                .system_prompt_override
                .as_deref()
                .unwrap_or(super::NATIVE_SYSTEM_PROMPT),
        )
    }

    fn parse_event(&self, _value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        Ok(Vec::new())
    }

    fn build_request(&self, prompt: &str) -> HttpRequest {
        self.build_messages_request_with_tools(&[ProviderMessage::user(prompt)], &[])
    }

    fn build_messages_request(&self, messages: &[ProviderMessage]) -> HttpRequest {
        self.build_messages_request_with_tools(messages, &[])
    }

    fn build_messages_request_with_tools(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> HttpRequest {
        let serialized_messages: Vec<Value> = messages
            .iter()
            .map(|m| {
                let text = if m.content_blocks.is_empty() {
                    m.content.clone()
                } else {
                    let mut buf = String::new();
                    for block in &m.content_blocks {
                        if let super::ProviderContentBlock::Text(t) = block {
                            buf.push_str(t);
                        }
                    }
                    if buf.is_empty() {
                        m.content.clone()
                    } else {
                        buf
                    }
                };
                json!({
                    "role": m.role,
                    "content": text,
                    "name": m.name,
                    "tool_call_id": m.tool_call_id,
                })
            })
            .collect();
        let system_prompt = self
            .config
            .system_prompt_override
            .as_deref()
            .unwrap_or(super::NATIVE_SYSTEM_PROMPT);
        let body = json!({
            "model": self.config.model,
            "reasoning_effort": self.config.reasoning_effort,
            "system": system_prompt,
            "messages": serialized_messages,
            "tools": tools,
        });
        let body_str = body.to_string();
        let parsed_tools: Vec<McpToolDefinition> = tools
            .iter()
            .filter_map(|t| {
                let name = t.get("name").and_then(Value::as_str)?.to_owned();
                let description = t
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let input_schema = t
                    .get("input_schema")
                    .or_else(|| t.get("parameters"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                Some(McpToolDefinition {
                    name,
                    description,
                    input_schema,
                })
            })
            .collect();
        let body_hash = fnv1a_bytes(body_str.as_bytes());
        if let Ok(mut slot) = self.pending.lock() {
            *slot = Some(PendingAcpPayload {
                body_hash,
                model: self.config.model.clone(),
                effort: self.config.reasoning_effort.clone(),
                system_prompt: system_prompt.to_owned(),
                messages: serialized_messages,
                tools: parsed_tools,
            });
        }
        HttpRequest {
            url: ANTIGRAVITY_DEFAULT_BASE_URL.into(),
            headers: Vec::new(),
            body: body_str,
        }
    }

    fn stream_acp<'a>(
        &'a self,
        client: &'a Client,
        request: PreparedProviderRequest,
        events_tx: tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'a>> {
        Box::pin(async move {
            let body_hash = fnv1a_bytes(&request.body);
            let pending = self
                .pending
                .lock()
                .ok()
                .and_then(|mut slot| {
                    slot.as_ref()
                        .is_some_and(|p| p.body_hash == body_hash)
                        .then(|| slot.take())
                        .flatten()
                });
            let (model, effort, system_prompt, messages, tools) = if let Some(p) = pending {
                (p.model, p.effort, p.system_prompt, p.messages, p.tools)
            } else {
                let body: Value =
                    serde_json::from_slice(&request.body).map_err(|_| {
                        ProviderError::InvalidResponse {
                            message: "Antigravity ACP request body is invalid JSON".into(),
                        }
                    })?;
                let model = body
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or(&self.config.model)
                    .to_owned();
                let effort = body
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let system_prompt = body
                    .get("system")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let messages = body
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let tools = body
                    .get("tools")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|t| {
                                let name = t.get("name").and_then(Value::as_str)?.to_owned();
                                let description = t
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned();
                                let input_schema = t
                                    .get("input_schema")
                                    .or_else(|| t.get("parameters"))
                                    .cloned()
                                    .unwrap_or_else(
                                        || json!({ "type": "object", "properties": {} }),
                                    );
                                Some(McpToolDefinition {
                                    name,
                                    description,
                                    input_schema,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (model, effort, system_prompt, messages, tools)
            };

            let step = host::AcpStepInput {
                model,
                effort,
                system_prompt,
                messages,
                tools,
                credential: self.credential.clone(),
                cwd: self.cwd.clone(),
                session_key: self.session_key.clone(),
            };
            host::run_acp_step(client, step, events_tx).await
        })
    }
}

fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::mcp_bridge::{McpBridge, McpToolOutput};
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    #[test]
    fn auth_url_parser_validates_client_id_and_extracts_code() {
        let mut parser = AgyAuthUrlParser::default();
        let url = format!(
            "https://accounts.google.com/o/oauth2/v2/auth?client_id={AGY_OAUTH_CLIENT_ID}&scope=openid"
        );
        assert_eq!(parser.push("Open this URL:\n", false).unwrap(), None);
        assert_eq!(parser.push(&format!("{url}\n"), false).unwrap(), Some(url));

        let mut bad = AgyAuthUrlParser::default();
        assert!(bad
            .push(
                "https://accounts.google.com/o/oauth2/v2/auth?client_id=wrong\n",
                false
            )
            .is_err());

        assert_eq!(
            agy_authorization_code("http://localhost:8080/cb?code=abc123&state=s").unwrap(),
            "abc123"
        );
        assert_eq!(agy_authorization_code("  raw_code_42  ").unwrap(), "raw_code_42");
        assert!(agy_authorization_code("   ").is_err());
    }

    #[test]
    fn stored_credentials_parse_and_stage_roundtrip() {
        let raw = json!({
            "auth_method": "consumer",
            "id_token_email": "dev@example.com",
            "token": {
                "access_token": "ya29.access",
                "refresh_token": "1//refresh",
                "expiry": "2030-01-02T03:04:05Z"
            }
        });
        let parsed = parse_agy_stored_credentials(&raw).unwrap();
        assert_eq!(parsed.access, "ya29.access");
        assert_eq!(parsed.refresh, "1//refresh");
        assert_eq!(parsed.email.as_deref(), Some("dev@example.com"));
        assert!(parsed.expires_ms > 1_800_000_000_000);

        let tmp = std::env::temp_dir().join(format!("slim-agy-cred-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        stage_agy_credentials(&parsed, &tmp).unwrap();
        let exported = export_agy_credentials(&tmp).unwrap();
        assert_eq!(exported.access, parsed.access);
        assert_eq!(exported.refresh, parsed.refresh);
        assert_eq!(exported.email, parsed.email);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn keychain_credentials_decode_go_keyring_and_tz_offset_expiry() {
        let raw = json!({
            "auth_method": "consumer",
            "id_token_email": "dev@example.com",
            "token": {
                "access_token": "ya29.access",
                "refresh_token": "1//refresh",
                "expiry": "2030-01-02T00:04:05.500-03:00"
            }
        });
        let raw_bytes = serde_json::to_vec(&raw).unwrap();
        let b64 = encode_b64_std(&raw_bytes);
        let prefixed =
            credentials::parse_agy_keychain_credentials(&format!("go-keyring-base64:{b64}\n"))
                .unwrap();
        let unprefixed = credentials::parse_agy_keychain_credentials(&b64).unwrap();
        assert_eq!(prefixed, unprefixed);
        assert_eq!(prefixed.access, "ya29.access");
        assert_eq!(prefixed.refresh, "1//refresh");
        assert_eq!(prefixed.email.as_deref(), Some("dev@example.com"));
        // 00:04:05.500-03:00 == 03:04:05.500Z
        assert_eq!(
            prefixed.expires_ms,
            credentials::parse_rfc3339_ms("2030-01-02T03:04:05.500Z").unwrap()
        );
        assert_eq!(
            credentials::parse_rfc3339_ms("2030-01-02T05:04:05+02:00").unwrap(),
            credentials::parse_rfc3339_ms("2030-01-02T03:04:05Z").unwrap()
        );
        assert!(credentials::parse_agy_keychain_credentials("not a keyring payload").is_err());
        assert!(credentials::parse_agy_keychain_credentials("   ").is_err());
    }

    #[test]
    fn prompt_blocks_inject_system_reminder_once() {
        let mut pending = Some("You are Slim.".to_owned());
        let first = host::build_prompt_blocks(pending.take(), "hello");
        assert_eq!(
            first,
            vec![
                json!({ "type": "text", "text": "<system-reminder>\nYou are Slim.\n</system-reminder>" }),
                json!({ "type": "text", "text": "hello" }),
            ]
        );
        let second = host::build_prompt_blocks(pending.take(), "again");
        assert_eq!(second, vec![json!({ "type": "text", "text": "again" })]);
    }

    fn encode_b64_std(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
            let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn model_value_and_quota_notice_work() {
        let advertised = vec![
            "gemini-4-carbon".to_owned(),
            "gemini-4-hydrogen-high".to_owned(),
        ];
        assert_eq!(
            agy_model_value("gemini-4-carbon", Some("high"), Some(&advertised)),
            "gemini-4-carbon"
        );
        assert_eq!(
            agy_model_value("gemini-4-hydrogen", Some("high"), Some(&advertised)),
            "gemini-4-hydrogen-high"
        );
        assert!(matches!(
            quota_notice_error("⚠ API error: RESOURCE_EXHAUSTED (code 429)"),
            Some(ProviderError::Http { status: 429, .. })
        ));
    }

    #[tokio::test]
    async fn mcp_bridge_lists_tools_and_parks_calls() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let bridge = McpBridge::start(
            vec![McpToolDefinition {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: json!({ "type": "object" }),
            }],
            tx,
        )
        .await
        .unwrap();
        let stream = TcpStream::connect(("127.0.0.1", bridge.port())).await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r).lines();

        w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let listed: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(listed["result"]["tools"][0]["name"], "read");

        w.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"read\",\"arguments\":{\"path\":\"a.rs\"}}}\n",
        )
        .await
        .unwrap();
        let parked = rx.recv().await.unwrap();
        assert_eq!(parked.name, "read");
        assert_eq!(parked.arguments["path"], "a.rs");
        let _ = parked.reply.send(McpToolOutput::text("ok-content", false));

        let resp: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(resp["id"], 2);
        assert_eq!(resp["result"]["content"][0]["text"], "ok-content");

        // Dynamic tool update notifies connected clients and updates tools/list.
        bridge
            .update_tools(vec![
                McpToolDefinition {
                    name: "read".into(),
                    description: "Read a file".into(),
                    input_schema: json!({ "type": "object" }),
                },
                McpToolDefinition {
                    name: "write".into(),
                    description: "Write a file".into(),
                    input_schema: json!({ "type": "object" }),
                },
            ])
            .await;
        let notice: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(notice["method"], "notifications/tools/list_changed");

        w.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let listed2: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(listed2["result"]["tools"].as_array().unwrap().len(), 2);
        assert_eq!(listed2["result"]["tools"][1]["name"], "write");
    }

    #[test]
    fn adapter_session_keys_are_unique_and_respect_explicit_session_id() {
        let cred = AgyCredential {
            access: "ya29.test".into(),
            refresh: "1//ref".into(),
            expires_ms: u64::MAX / 2,
            email: None,
            account_id: None,
        };
        let mk_cfg = || {
            ProviderConfig::openai(ANTIGRAVITY_DEFAULT_BASE_URL, ANTIGRAVITY_DEFAULT_MODEL, "")
        };
        let a = AntigravityCliAdapter::new(mk_cfg(), cred.clone(), PathBuf::from("."));
        let b = AntigravityCliAdapter::new(mk_cfg(), cred.clone(), PathBuf::from("."));
        assert_ne!(
            a.session_key(),
            b.session_key(),
            "two adapters in the same process must not collide on HOST_POOL"
        );
        let c = AntigravityCliAdapter::new(mk_cfg(), cred, PathBuf::from("."))
            .with_session_id("sess-42");
        assert_eq!(c.session_key(), "sess-42");
    }

    #[test]
    fn extract_config_current_value_reads_session_defaults() {
        let payload = json!({
            "sessionId": "s1",
            "configOptions": [
                { "id": "model", "currentValue": "gemini-4-carbon", "options": [] },
                { "id": "thought_level", "currentValue": "high", "options": [] }
            ]
        });
        assert_eq!(
            host::extract_config_current_value(&payload, "model").as_deref(),
            Some("gemini-4-carbon")
        );
        assert_eq!(
            host::extract_config_current_value(&payload, "thought_level").as_deref(),
            Some("high")
        );
        assert_eq!(host::extract_config_current_value(&payload, "missing"), None);
    }

    #[test]
    fn format_transcript_preserves_latest_user_prompt_and_assistant_reply_under_cap() {
        let huge_tool_output = "x".repeat(40_000);
        let mut messages = vec![json!({ "role": "user", "content": "Analyze Teams architecture" })];
        for i in 0..10 {
            messages.push(json!({
                "role": "tool",
                "name": format!("read_{i}"),
                "content": huge_tool_output,
            }));
        }
        messages.push(json!({
            "role": "assistant",
            "content": "Here are the 5 bugs I found in Teams."
        }));
        messages.push(json!({
            "role": "user",
            "content": "Corrija todos os erros detectados por favor."
        }));

        let transcript = host::format_transcript(&messages);
        assert!(
            transcript.len() <= 105 * 1024,
            "transcript ({} bytes) must stay well below agy acp's 191 KiB USER_INPUT cutoff",
            transcript.len()
        );
        assert!(
            transcript.contains("Here are the 5 bugs I found in Teams."),
            "must preserve the previous assistant reply"
        );
        assert!(
            transcript.ends_with("Corrija todos os erros detectados por favor."),
            "must preserve the latest user prompt at the very end"
        );
    }

    #[test]
    fn parked_results_match_even_when_developer_message_trails_tool_results() {
        let mut parked = std::collections::HashSet::new();
        parked.insert("agy_call_1_4".to_owned());
        let messages = vec![
            json!({ "role": "user", "content": "check code" }),
            json!({ "role": "assistant", "content": "" }),
            json!({ "role": "tool", "tool_call_id": "agy_call_1_4", "content": "file body" }),
            json!({ "role": "developer", "content": "Runtime budget reminder" }),
        ];
        assert!(host::has_matching_parked_results_in(&parked, &messages));
    }
}
