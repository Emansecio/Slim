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

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use binary::{agy_gemini_dir, agy_platform_key, agy_root_dir, resolve_agy_binary};
pub use credentials::{
    agy_authorization_code, agy_credential_env, agy_credential_key, agy_credential_version,
    export_agy_credentials, parse_agy_stored_credentials, refresh_agy_credentials,
    stage_agy_credentials, AgyAuthUrlParser, AgyCredential, AGY_OAUTH_CLIENT_ID,
};
pub use host::{agy_model_value, probe_antigravity_models, quota_notice_error};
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

pub struct AntigravityCliAdapter {
    config: ProviderConfig,
    credential: AgyCredential,
    cwd: PathBuf,
    session_key: String,
}

impl AntigravityCliAdapter {
    pub fn new(config: ProviderConfig, credential: AgyCredential, cwd: PathBuf) -> Self {
        let session_key = format!("slim-{}", std::process::id());
        Self {
            config,
            credential,
            cwd,
            session_key,
        }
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
                json!({
                    "role": m.role,
                    "content": m.content,
                    "name": m.name,
                    "tool_call_id": m.tool_call_id,
                })
            })
            .collect();
        let body = json!({
            "model": self.config.model,
            "reasoning_effort": self.config.reasoning_effort,
            "system": self.config.system_prompt_override.as_deref().unwrap_or(super::NATIVE_SYSTEM_PROMPT),
            "messages": serialized_messages,
            "tools": tools,
        });
        HttpRequest {
            url: ANTIGRAVITY_DEFAULT_BASE_URL.into(),
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn stream_acp<'a>(
        &'a self,
        client: &'a Client,
        request: PreparedProviderRequest,
        events_tx: tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'a>> {
        Box::pin(async move {
            let body: Value =
                serde_json::from_slice(&request.body).map_err(|_| ProviderError::InvalidResponse {
                    message: "Antigravity ACP request body is invalid JSON".into(),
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
                                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                            Some(McpToolDefinition {
                                name,
                                description,
                                input_schema,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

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
    }
}
