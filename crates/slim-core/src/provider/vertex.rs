//! Native Google Vertex AI (`streamGenerateContent?alt=sse`) adapter.
//! Supports both Vertex Express API keys (`x-goog-api-key`) and Google Cloud
//! Application Default Credentials (`authorized_user` refresh token via
//! `oauth2.googleapis.com/token`, with `gcloud auth application-default
//! print-access-token` fallback for service accounts and external accounts).

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{
    fnv1a64, normalize_messages, ChatReasoning, HttpRequest, PreparedProviderRequest,
    ProviderAdapter, ProviderCapabilities, ProviderContentBlock, ProviderError, ProviderEvent,
    ProviderKind, ProviderMessage, StreamWire, UsageBreakdown, DEFAULT_MAX_OUTPUT_TOKENS,
};
use crate::ReasoningClassification;

pub const VERTEX_DEFAULT_BASE_URL: &str = "https://aiplatform.googleapis.com/v1";
pub const VERTEX_DEFAULT_MODEL: &str = "gemini-3.1-pro-preview";
pub const VERTEX_ADC_MARKER: &str = "adc";

const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);
const OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

const REASONING_LMH: &[&str] = &["low", "medium", "high"];
const REASONING_LMHX: &[&str] = &["low", "medium", "high", "xhigh"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VertexModel {
    pub id: &'static str,
    pub name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub accepts_images: bool,
    pub reasoning_levels: &'static [&'static str],
}

const fn model(
    id: &'static str,
    name: &'static str,
    context_window: u64,
    max_output_tokens: u32,
    reasoning_levels: &'static [&'static str],
) -> VertexModel {
    VertexModel {
        id,
        name,
        context_window,
        max_output_tokens,
        accepts_images: true,
        reasoning_levels,
    }
}

/// Bundled catalog mirroring Pi's `google-vertex.json` plus Gemini 2.5 fallback.
const MODELS: &[VertexModel] = &[
    model(
        "gemini-4-neon",
        "Gemini 4 Neon",
        1_048_576,
        65_536,
        REASONING_LMHX,
    ),
    model(
        "gemini-4-hydrogen",
        "Gemini 4 Hydrogen",
        1_048_576,
        65_536,
        REASONING_LMHX,
    ),
    model(
        "gemini-4-carbon",
        "Gemini 4 Carbon",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-4-argon",
        "Gemini 4 Argon",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.8-flash",
        "Gemini 3.8 Flash",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.7-flash",
        "Gemini 3.7 Flash",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.6-flash",
        "Gemini 3.6 Flash",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.5-flash",
        "Gemini 3.5 Flash",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.5-flash-lite",
        "Gemini 3.5 Flash Lite",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.1-pro-preview",
        "Gemini 3.1 Pro Preview",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.1-pro-preview-customtools",
        "Gemini 3.1 Pro Preview Custom Tools",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3.1-flash-lite",
        "Gemini 3.1 Flash Lite",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-3-flash-preview",
        "Gemini 3 Flash Preview",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-robotics-er-2-preview",
        "Gemini Robotics-ER 2 Preview",
        131_072,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-2.5-pro",
        "Gemini 2.5 Pro",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
    model(
        "gemini-2.5-flash",
        "Gemini 2.5 Flash",
        1_048_576,
        65_536,
        REASONING_LMH,
    ),
];

pub fn vertex_models() -> &'static [VertexModel] {
    MODELS
}

pub fn vertex_model(id: &str) -> Option<&'static VertexModel> {
    MODELS.iter().find(|m| m.id == id)
}

pub fn is_vertex_model_id(id: &str) -> bool {
    let trimmed = id.trim();
    if vertex_model(trimmed).is_some() {
        return true;
    }
    trimmed.starts_with("gemini-")
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Clone, Debug)]
struct CachedVertexToken {
    access_token: String,
    expires_at: Instant,
}

#[derive(Clone, Debug)]
enum VertexAuth {
    ApiKey(String),
    Adc {
        project: String,
        location: String,
        token_cache: Arc<Mutex<Option<CachedVertexToken>>>,
    },
}

#[derive(Deserialize)]
struct AdcFile {
    #[serde(rename = "type")]
    cred_type: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
    quota_project_id: Option<String>,
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: u64,
}

fn adc_file_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("gcloud")
            .join("application_default_credentials.json"),
    )
}

fn read_adc_file(path: &Path) -> Option<AdcFile> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn cached_gcloud_project() -> Option<String> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let output = std::process::Command::new("gcloud")
                .args(["config", "get-value", "project"])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            (!text.is_empty() && text != "(unset)").then_some(text)
        })
        .clone()
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn resolve_adc_project_and_location(
    explicit_project: Option<&str>,
    explicit_location: Option<&str>,
) -> Option<(String, String)> {
    let adc = adc_file_path().and_then(|p| read_adc_file(&p));
    let project = explicit_project
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_env("GOOGLE_CLOUD_PROJECT"))
        .or_else(|| non_empty_env("GCLOUD_PROJECT"))
        .or_else(|| {
            adc.as_ref()
                .and_then(|a| a.quota_project_id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(cached_gcloud_project)?;
    let location = explicit_location
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_env("GOOGLE_CLOUD_LOCATION"))
        .or_else(|| non_empty_env("VERTEX_LOCATION"))
        .unwrap_or_else(|| "global".to_owned());
    Some((project, location))
}

/// True when an ADC credentials file exists and a GCP project can be resolved.
pub fn has_vertex_adc_config() -> bool {
    let Some(path) = adc_file_path() else {
        return false;
    };
    if !path.is_file() {
        return false;
    }
    resolve_adc_project_and_location(None, None).is_some()
}

fn parse_adc_spec(api_key: &str) -> Option<(Option<String>, Option<String>)> {
    let trimmed = api_key.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("adc")
        || trimmed.eq_ignore_ascii_case("gcp-vertex-credentials")
    {
        return Some((None, None));
    }
    let rest = trimmed
        .strip_prefix("adc:")
        .or_else(|| trimmed.strip_prefix("ADC:"))?;
    let mut parts = rest.splitn(2, ':');
    let project = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let location = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((project, location))
}

fn stream_generate_url(base_url: &str, model: &str, auth: &VertexAuth) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let is_default_base = base.is_empty() || base == VERTEX_DEFAULT_BASE_URL;
    match auth {
        VertexAuth::Adc {
            project, location, ..
        } => {
            if is_default_base {
                let host = if location == "global" {
                    "https://aiplatform.googleapis.com/v1".to_owned()
                } else {
                    format!("https://{location}-aiplatform.googleapis.com/v1")
                };
                format!("{host}/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse")
            } else {
                format!("{base}/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse")
            }
        }
        VertexAuth::ApiKey(_) => {
            let root = if base.is_empty() {
                VERTEX_DEFAULT_BASE_URL
            } else {
                base
            };
            format!("{root}/publishers/google/models/{model}:streamGenerateContent?alt=sse")
        }
    }
}

fn gemini_major_version(model_id: &str) -> Option<u32> {
    let lower = model_id.to_ascii_lowercase();
    let idx = lower.find("gemini-")?;
    let rest = &lower[idx + "gemini-".len()..];
    let rest = rest.strip_prefix("live-").unwrap_or(rest);
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn uses_thinking_level(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    if let Some(major) = gemini_major_version(&lower) {
        if major >= 3 {
            return true;
        }
    }
    lower == "gemini-flash-latest"
        || lower == "gemini-flash-lite-latest"
        || lower.contains("gemma-4")
        || lower.contains("gemma4")
}

fn requires_tool_call_id(model_id: &str) -> bool {
    gemini_major_version(model_id).is_some_and(|major| major >= 3)
}

fn normalize_call_id(id: &str, model_id: &str) -> String {
    if !requires_tool_call_id(model_id) {
        return id.to_owned();
    }
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

pub(super) fn rewrite_vertex_model_url(url: &str, target_model: &str) -> Option<String> {
    let target = target_model.trim();
    if target.is_empty() {
        return None;
    }
    let path_end = url.find(['?', '#']).unwrap_or(url.len());
    let path = &url[..path_end];
    let marker = "/models/";
    let start = path.rfind(marker)? + marker.len();
    let colon = path[start..].find(':')? + start;
    let mut out = String::with_capacity(url.len() + target.len());
    out.push_str(&url[..start]);
    out.push_str(target);
    out.push_str(&url[colon..]);
    Some(out)
}

pub(super) fn rewrite_vertex_thinking_config(body: &mut Value, target_model: &str) -> bool {
    let Some(gen_cfg) = body
        .get_mut("generationConfig")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let target_uses_level = uses_thinking_level(target_model);
    let next_config = {
        let Some(thinking) = gen_cfg.get("thinkingConfig").and_then(Value::as_object) else {
            return false;
        };
        let inferred_effort = if target_uses_level {
            if let Some(budget) = thinking.get("thinkingBudget").and_then(Value::as_i64) {
                Some(match budget {
                    0 => "off",
                    1..=1024 => "minimal",
                    1025..=2048 => "low",
                    2049..=8192 => "medium",
                    _ => "high",
                })
            } else if thinking.get("thinkingLevel").and_then(Value::as_str) == Some("XHIGH")
                && !vertex_model(target_model).is_some_and(|m| m.reasoning_levels.contains(&"xhigh"))
            {
                Some("high")
            } else {
                None
            }
        } else {
            thinking.get("thinkingLevel").and_then(Value::as_str)
        };
        let Some(effort) = inferred_effort else {
            return false;
        };
        build_thinking_config(target_model, Some(effort))
    };
    match next_config {
        Some(next) => {
            if gen_cfg.get("thinkingConfig") == Some(&next) {
                return false;
            }
            gen_cfg.insert("thinkingConfig".into(), next);
            true
        }
        None => gen_cfg.remove("thinkingConfig").is_some(),
    }
}

fn build_thinking_config(model_id: &str, effort: Option<&str>) -> Option<Value> {
    let effort = effort.map(str::trim).filter(|s| !s.is_empty())?;
    let lower = effort.to_ascii_lowercase();
    if matches!(lower.as_str(), "off" | "none") {
        if uses_thinking_level(model_id) {
            return None;
        }
        return Some(json!({ "thinkingBudget": 0 }));
    }
    if uses_thinking_level(model_id) {
        let level = match lower.as_str() {
            "minimal" => "MINIMAL",
            "low" => "LOW",
            "medium" => "MEDIUM",
            "xhigh" | "max" | "ultra" => {
                if vertex_model(model_id).is_some_and(|m| m.reasoning_levels.contains(&"xhigh")) {
                    "XHIGH"
                } else {
                    "HIGH"
                }
            }
            _ => "HIGH",
        };
        Some(json!({
            "includeThoughts": true,
            "thinkingLevel": level,
        }))
    } else {
        let budget = match lower.as_str() {
            "minimal" => 1024,
            "low" => 2048,
            "medium" => 8192,
            "high" | "xhigh" | "max" | "ultra" => {
                if model_id.contains("2.5-pro") {
                    32768
                } else {
                    24576
                }
            }
            _ => -1,
        };
        Some(json!({
            "includeThoughts": true,
            "thinkingBudget": budget,
        }))
    }
}

fn rewrite_schema_value(value: &Value, is_name_map: bool) -> Value {
    match value {
        Value::Array(items) => {
            Value::Array(items.iter().map(|i| rewrite_schema_value(i, false)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, val) in map {
                let next_name_map = matches!(
                    key.as_str(),
                    "properties"
                        | "patternProperties"
                        | "$defs"
                        | "definitions"
                        | "dependentSchemas"
                        | "dependencies"
                );
                let next_subschema = matches!(
                    key.as_str(),
                    "additionalProperties"
                        | "unevaluatedProperties"
                        | "propertyNames"
                        | "items"
                        | "prefixItems"
                        | "additionalItems"
                        | "unevaluatedItems"
                        | "contains"
                        | "allOf"
                        | "anyOf"
                        | "oneOf"
                        | "not"
                        | "if"
                        | "then"
                        | "else"
                        | "contentSchema"
                );
                let rewritten = if is_name_map || next_subschema {
                    rewrite_schema_value(val, false)
                } else if next_name_map {
                    rewrite_schema_value(val, true)
                } else {
                    val.clone()
                };
                out.insert(key.clone(), rewritten);
            }
            if !is_name_map && !out.contains_key("enum") {
                if let Some(const_val) = out.get("const") {
                    if const_val.is_string() || const_val.is_number() {
                        let v = out.remove("const").expect("const present");
                        out.insert("enum".into(), Value::Array(vec![v]));
                    }
                }
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

fn convert_tools(tools: &[Value]) -> Option<Value> {
    if tools.is_empty() {
        return None;
    }
    let mut declarations = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool
            .get("name")
            .or_else(|| tool.get("function").and_then(|f| f.get("name")))
            .and_then(Value::as_str);
        let Some(name) = name else {
            continue;
        };
        let description = tool
            .get("description")
            .or_else(|| tool.get("function").and_then(|f| f.get("description")))
            .and_then(Value::as_str)
            .unwrap_or("");
        let params = tool
            .get("input_schema")
            .or_else(|| tool.get("parameters"))
            .or_else(|| tool.get("function").and_then(|f| f.get("parameters")))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        declarations.push(json!({
            "name": name,
            "description": description,
            "parametersJsonSchema": rewrite_schema_value(&params, false),
        }));
    }
    (!declarations.is_empty()).then_some(json!([{ "functionDeclarations": declarations }]))
}

pub struct GoogleVertexAdapter {
    model_id: String,
    endpoint: String,
    auth: VertexAuth,
    system_prompt: Option<String>,
    reasoning_effort: Option<String>,
    max_output_tokens: u32,
    response_cache_scope_id: Option<u64>,
    accepts_images: bool,
    next_call_seq: Arc<AtomicU64>,
}

impl GoogleVertexAdapter {
    pub fn new(
        endpoint: &str,
        model: &str,
        api_key: &str,
        reasoning_effort: Option<&str>,
    ) -> Result<Self, ProviderError> {
        let model_id = model.trim();
        if !is_vertex_model_id(model_id) {
            return Err(ProviderError::invalid(format!(
                "unsupported Google Vertex AI model: {model_id}"
            )));
        }
        let auth = if let Some((explicit_proj, explicit_loc)) = parse_adc_spec(api_key) {
            let (project, location) = resolve_adc_project_and_location(
                explicit_proj.as_deref(),
                explicit_loc.as_deref(),
            )
            .ok_or_else(|| {
                ProviderError::invalid(
                    "Vertex AI ADC requires a GCP project (set GOOGLE_CLOUD_PROJECT, quota_project_id in ADC, or pass adc:<project>:<location>)",
                )
            })?;
            VertexAuth::Adc {
                project,
                location,
                token_cache: Arc::new(Mutex::new(None)),
            }
        } else {
            VertexAuth::ApiKey(api_key.trim().to_owned())
        };
        let url = stream_generate_url(endpoint, model_id, &auth);
        let accepts_images = vertex_model(model_id).map_or(true, |m| m.accepts_images);
        let max_output_tokens = vertex_model(model_id)
            .map_or(DEFAULT_MAX_OUTPUT_TOKENS, |m| m.max_output_tokens);
        Ok(Self {
            model_id: model_id.to_owned(),
            endpoint: url,
            auth,
            system_prompt: None,
            reasoning_effort: reasoning_effort
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            max_output_tokens,
            response_cache_scope_id: None,
            accepts_images,
            next_call_seq: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        let p = prompt.into();
        self.system_prompt = (!p.trim().is_empty()).then_some(p);
        self
    }

    pub fn with_response_cache_scope_id(mut self, id: u64) -> Self {
        self.response_cache_scope_id = Some(id);
        self
    }

    pub fn with_max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = tokens.max(1);
        self
    }

    fn base_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("accept".into(), "text/event-stream".into()),
            ("content-type".into(), "application/json".into()),
        ];
        if let VertexAuth::ApiKey(key) = &self.auth {
            headers.push(("x-goog-api-key".into(), key.clone()));
        }
        headers
    }

    fn build_contents(&self, messages: &[ProviderMessage]) -> Vec<Value> {
        let mut contents: Vec<Value> = Vec::new();
        let mut call_names: HashMap<String, String> = HashMap::new();
        for msg in messages {
            match msg.role.as_str() {
                "system" => {
                    // Leading system prompt is carried via `systemInstruction`.
                }
                "user" => {
                    let mut parts = Vec::new();
                    if !msg.content.is_empty() {
                        let dup_in_blocks = msg.content_blocks.iter().any(|block| {
                            matches!(block, ProviderContentBlock::Text(text) if text == &msg.content)
                        });
                        if !dup_in_blocks {
                            parts.push(json!({ "text": msg.content }));
                        }
                    }
                    for block in &msg.content_blocks {
                        match block {
                            ProviderContentBlock::Text(text) if !text.is_empty() => {
                                parts.push(json!({ "text": text }));
                            }
                            ProviderContentBlock::Image { media_type, data } => {
                                parts.push(json!({
                                    "inlineData": {
                                        "mimeType": media_type,
                                        "data": data,
                                    }
                                }));
                            }
                            _ => {}
                        }
                    }
                    if !parts.is_empty() {
                        contents.push(json!({ "role": "user", "parts": parts }));
                    }
                }
                "assistant" => {
                    let mut parts = Vec::new();
                    let mut text_sig: Option<String> = None;
                    let mut call_sigs: HashMap<String, String> = HashMap::new();
                    if let Some(reasoning) =
                        msg.chat_reasoning.as_ref().filter(|r| r.belongs_to(self))
                    {
                        for detail in &reasoning.details {
                            match detail.get("type").and_then(Value::as_str) {
                                Some("vertex_thought") => {
                                    let text = detail
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    let sig = detail.get("signature").and_then(Value::as_str);
                                    if !text.is_empty() || sig.is_some() {
                                        let mut part = json!({
                                            "thought": true,
                                            "text": text,
                                        });
                                        if let Some(sig) = sig {
                                            part["thoughtSignature"] = Value::String(sig.into());
                                        }
                                        parts.push(part);
                                    }
                                }
                                Some("vertex_text_sig") => {
                                    if let Some(sig) =
                                        detail.get("signature").and_then(Value::as_str)
                                    {
                                        text_sig = Some(sig.to_owned());
                                    }
                                }
                                Some("vertex_call_sig") => {
                                    if let (Some(id), Some(sig)) = (
                                        detail.get("id").and_then(Value::as_str),
                                        detail.get("signature").and_then(Value::as_str),
                                    ) {
                                        call_sigs.insert(id.to_owned(), sig.to_owned());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if !msg.content.trim().is_empty() || text_sig.is_some() {
                        let mut part = json!({ "text": msg.content });
                        if let Some(sig) = text_sig {
                            part["thoughtSignature"] = Value::String(sig);
                        }
                        parts.push(part);
                    }
                    let include_id = requires_tool_call_id(&self.model_id);
                    for tc in &msg.tool_calls {
                        call_names.insert(tc.id.clone(), tc.name.clone());
                        let norm_id = normalize_call_id(&tc.id, &self.model_id);
                        let args = serde_json::from_str::<Value>(&tc.arguments)
                            .unwrap_or_else(|_| json!({}));
                        let mut fc = json!({
                            "name": tc.name,
                            "args": args,
                        });
                        if include_id {
                            fc["id"] = Value::String(norm_id);
                        }
                        let mut part = json!({ "functionCall": fc });
                        if let Some(sig) = call_sigs.get(&tc.id) {
                            part["thoughtSignature"] = Value::String(sig.clone());
                        }
                        parts.push(part);
                    }
                    if !parts.is_empty() {
                        contents.push(json!({ "role": "model", "parts": parts }));
                    }
                }
                "tool" => {
                    let tool_name = msg
                        .name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            msg.tool_call_id
                                .as_deref()
                                .and_then(|id| call_names.get(id).map(String::as_str))
                        })
                        .unwrap_or("tool");
                    let mut text_value = msg.content.clone();
                    let mut image_parts = Vec::new();
                    if !msg.content_blocks.is_empty() {
                        let mut texts = Vec::new();
                        for block in &msg.content_blocks {
                            match block {
                                ProviderContentBlock::Text(t) => texts.push(t.as_str()),
                                ProviderContentBlock::Image { media_type, data } => {
                                    image_parts.push(json!({
                                        "inlineData": {
                                            "mimeType": media_type,
                                            "data": data,
                                        }
                                    }));
                                }
                                _ => {}
                            }
                        }
                        if !texts.is_empty() {
                            text_value = texts.join("\n");
                        }
                    }
                    let response_obj = if msg.is_error {
                        json!({ "error": text_value })
                    } else {
                        json!({ "output": text_value })
                    };
                    let mut fr = json!({
                        "name": tool_name,
                        "response": response_obj,
                    });
                    if !image_parts.is_empty() {
                        fr["parts"] = Value::Array(image_parts);
                    }
                    if requires_tool_call_id(&self.model_id) {
                        if let Some(id) = msg.tool_call_id.as_deref() {
                            fr["id"] = Value::String(normalize_call_id(id, &self.model_id));
                        }
                    }
                    let part = json!({ "functionResponse": fr });
                    let merge_into_prev = contents
                        .last()
                        .and_then(|c| {
                            (c.get("role").and_then(Value::as_str) == Some("user"))
                                .then(|| c.get("parts").and_then(Value::as_array))
                                .flatten()
                        })
                        .is_some_and(|parts| parts.iter().any(|p| p.get("functionResponse").is_some()));
                    if merge_into_prev {
                        if let Some(parts) = contents
                            .last_mut()
                            .and_then(|c| c.get_mut("parts"))
                            .and_then(Value::as_array_mut)
                        {
                            parts.push(part);
                            continue;
                        }
                    }
                    contents.push(json!({ "role": "user", "parts": [part] }));
                }
                _ => {}
            }
        }
        contents
    }

    fn request_body(&self, messages: &[ProviderMessage], tools: &[Value]) -> Value {
        let mut system_parts = Vec::new();
        if let Some(sys) = self.system_prompt.as_deref() {
            system_parts.push(sys.to_owned());
        }
        for msg in messages.iter().filter(|m| m.role == "system") {
            if !msg.content.trim().is_empty() {
                system_parts.push(msg.content.clone());
            }
        }
        let mut gen_config = Map::new();
        gen_config.insert(
            "maxOutputTokens".into(),
            Value::from(self.max_output_tokens),
        );
        if let Some(thinking) =
            build_thinking_config(&self.model_id, self.reasoning_effort.as_deref())
        {
            gen_config.insert("thinkingConfig".into(), thinking);
        }
        let mut body = json!({
            "contents": self.build_contents(messages),
            "generationConfig": Value::Object(gen_config),
        });
        if !system_parts.is_empty() {
            body["systemInstruction"] = json!({
                "parts": [{ "text": system_parts.join("\n\n") }]
            });
        }
        if let Some(tool_decls) = convert_tools(tools) {
            body["tools"] = tool_decls;
        }
        body
    }

    async fn fetch_adc_token(
        client: &Client,
        token_cache: &Arc<Mutex<Option<CachedVertexToken>>>,
    ) -> Result<String, ProviderError> {
        if let Ok(guard) = token_cache.lock() {
            if let Some(cached) = guard.as_ref() {
                if cached.expires_at > Instant::now() + TOKEN_REFRESH_MARGIN {
                    return Ok(cached.access_token.clone());
                }
            }
        }
        let adc = adc_file_path().and_then(|p| read_adc_file(&p));
        let fetched = if let Some(adc) = adc.as_ref().filter(|a| {
            a.cred_type.as_deref() == Some("authorized_user")
                && a.client_id.is_some()
                && a.client_secret.is_some()
                && a.refresh_token.is_some()
        }) {
            let resp = client
                .post(OAUTH_TOKEN_URL)
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("client_id", adc.client_id.as_deref().unwrap_or("")),
                    ("client_secret", adc.client_secret.as_deref().unwrap_or("")),
                    ("refresh_token", adc.refresh_token.as_deref().unwrap_or("")),
                ])
                .send()
                .await
                .map_err(|e| ProviderError::Transport {
                    safe_to_retry: true,
                    message: format!("Vertex ADC token refresh failed: {e}"),
                })?;
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                return Err(ProviderError::Http {
                    status,
                    message: format!("Vertex ADC token refresh returned HTTP {status}"),
                    retry_after: None,
                });
            }
            let body: OAuthTokenResponse = resp.json().await.map_err(|e| {
                ProviderError::InvalidResponse {
                    message: format!("invalid Vertex ADC token response: {e}"),
                }
            })?;
            let ttl = Duration::from_secs(body.expires_in.max(60));
            CachedVertexToken {
                access_token: body.access_token,
                expires_at: Instant::now() + ttl,
            }
        } else {
            let out = tokio::process::Command::new("gcloud")
                .args(["auth", "application-default", "print-access-token"])
                .output()
                .await
                .map_err(|e| ProviderError::Transport {
                    safe_to_retry: false,
                    message: format!("failed to run gcloud auth application-default print-access-token: {e}"),
                })?;
            if !out.status.success() {
                return Err(ProviderError::invalid(
                    "gcloud auth application-default print-access-token failed; run `gcloud auth application-default login`",
                ));
            }
            let token = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if token.is_empty() {
                return Err(ProviderError::invalid(
                    "gcloud returned an empty access token",
                ));
            }
            CachedVertexToken {
                access_token: token,
                expires_at: Instant::now() + Duration::from_secs(45 * 60),
            }
        };
        let access_token = fetched.access_token.clone();
        if let Ok(mut guard) = token_cache.lock() {
            *guard = Some(fetched);
        }
        Ok(access_token)
    }
}

impl ProviderAdapter for GoogleVertexAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::GoogleVertex
    }

    fn wire_kind(&self) -> ProviderKind {
        ProviderKind::GoogleVertex
    }

    fn stream_wire(&self) -> StreamWire {
        StreamWire::Sse
    }

    fn needs_preflight(&self) -> bool {
        matches!(self.auth, VertexAuth::Adc { .. })
    }

    fn connect_preflight<'a>(
        &'a self,
        client: &'a Client,
        mut request: PreparedProviderRequest,
    ) -> Pin<Box<dyn Future<Output = Result<PreparedProviderRequest, ProviderError>> + Send + 'a>>
    {
        let auth = self.auth.clone();
        Box::pin(async move {
            let VertexAuth::Adc {
                project,
                token_cache,
                ..
            } = auth
            else {
                return Ok(request);
            };
            let token = Self::fetch_adc_token(client, &token_cache).await?;
            request.push_sensitive_value(token.clone());
            request.headers.retain(|(name, _)| {
                !name.eq_ignore_ascii_case("authorization")
                    && !name.eq_ignore_ascii_case("x-goog-user-project")
            });
            request
                .headers
                .push(("Authorization".into(), format!("Bearer {token}")));
            request.headers.push(("x-goog-user-project".into(), project));
            Ok(request)
        })
    }

    fn on_http_error(&self, status: u16) {
        if status == 401 {
            if let VertexAuth::Adc { token_cache, .. } = &self.auth {
                if let Ok(mut guard) = token_cache.lock() {
                    *guard = None;
                }
            }
        }
    }

    fn fork_conversation(&self) -> Option<Self> {
        Some(Self {
            model_id: self.model_id.clone(),
            endpoint: self.endpoint.clone(),
            auth: self.auth.clone(),
            system_prompt: self.system_prompt.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            max_output_tokens: self.max_output_tokens,
            response_cache_scope_id: self.response_cache_scope_id,
            accepts_images: self.accepts_images,
            next_call_seq: Arc::clone(&self.next_call_seq),
        })
    }

    fn model(&self) -> &str {
        &self.model_id
    }

    fn accepts_tool_result_images(&self) -> bool {
        self.accepts_images
    }

    fn reasoning_classification(&self) -> Option<ReasoningClassification> {
        Some(ReasoningClassification::Text)
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            reports_cache_read_tokens: true,
            ..ProviderCapabilities::default()
        }
    }

    fn compaction_low_effort(&self) -> Option<&'static str> {
        Some("low")
    }

    fn fast_compaction_model(&self) -> Option<(&'static str, u64)> {
        if self.model_id.contains("flash-lite") {
            return None;
        }
        vertex_model("gemini-3.5-flash-lite").map(|m| (m.id, m.context_window))
    }

    fn response_cache_scope_id(&self) -> Option<u64> {
        self.response_cache_scope_id
    }

    fn reasoning_scope_fingerprint(&self) -> u64 {
        let raw = format!("vertex-v1:{}:{}", self.endpoint, self.model_id);
        let fp = fnv1a64(raw.as_bytes());
        if fp == 0 {
            1
        } else {
            fp
        }
    }

    fn system_prompt_for_budget(&self) -> Option<&str> {
        self.system_prompt.as_deref()
    }

    fn sensitive_values(&self) -> Vec<String> {
        match &self.auth {
            VertexAuth::ApiKey(key) if !key.is_empty() => vec![key.clone()],
            _ => Vec::new(),
        }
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
        HttpRequest {
            url: self.endpoint.clone(),
            headers: self.base_headers(),
            body: self.request_body(messages, tools).to_string(),
        }
    }

    fn prepare_messages_request_with_tools_checked(
        &self,
        messages: &[ProviderMessage],
        tools: &[Value],
    ) -> Result<PreparedProviderRequest, ProviderError> {
        normalize_messages(messages)?;
        let req = self.build_messages_request_with_tools(messages, tools);
        Ok(PreparedProviderRequest::from_http_request(req, self))
    }

    fn parse_event(&self, value: &Value) -> Result<Vec<ProviderEvent>, ProviderError> {
        if let Some(error) = value.get("error") {
            let status = error
                .get("code")
                .and_then(Value::as_u64)
                .and_then(|c| u16::try_from(c).ok());
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Vertex AI error")
                .to_owned();
            return Err(match status {
                Some(status) => ProviderError::Http {
                    status,
                    message,
                    retry_after: None,
                },
                None => ProviderError::InvalidResponse { message },
            });
        }
        let mut events = Vec::new();
        let mut reasoning_details = Vec::new();
        let mut saw_tool_call = false;
        let mut finish_reason: Option<&str> = None;
        let has_candidates = value
            .get("candidates")
            .and_then(Value::as_array)
            .is_some_and(|c| !c.is_empty());

        if let Some(candidate) = value
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        {
            finish_reason = candidate.get("finishReason").and_then(Value::as_str);
            if let Some(parts) = candidate
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    let sig = part.get("thoughtSignature").and_then(Value::as_str);
                    if part.get("thought").and_then(Value::as_bool) == Some(true) {
                        let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                        if !text.is_empty() {
                            events.push(ProviderEvent::ReasoningDelta(text.to_owned()));
                        }
                        if !text.is_empty() || sig.is_some() {
                            let mut detail = json!({
                                "type": "vertex_thought",
                                "index": 0,
                                "text": text,
                            });
                            if let Some(sig) = sig {
                                detail["signature"] = Value::String(sig.into());
                            }
                            reasoning_details.push(detail);
                        }
                        continue;
                    }
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            events.push(ProviderEvent::TextDelta(text.to_owned()));
                        }
                        if let Some(sig) = sig {
                            reasoning_details.push(json!({
                                "type": "vertex_text_sig",
                                "signature": sig,
                            }));
                        }
                    }
                    if let Some(fc) = part.get("functionCall") {
                        let seq = self.next_call_seq.fetch_add(1, Ordering::Relaxed);
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let id = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("fc_{seq}"));
                        let args = fc
                            .get("args")
                            .map(|a| a.to_string())
                            .unwrap_or_else(|| "{}".to_owned());
                        if let Some(sig) = sig {
                            reasoning_details.push(json!({
                                "type": "vertex_call_sig",
                                "id": id,
                                "signature": sig,
                            }));
                        }
                        events.push(ProviderEvent::ToolCallDelta {
                            index: Some(u32::try_from(seq).unwrap_or(u32::MAX)),
                            id: Some(id),
                            name: Some(name),
                            arguments: args,
                        });
                        saw_tool_call = true;
                    }
                }
            }
        }

        if !reasoning_details.is_empty() {
            events.push(ProviderEvent::ChatReasoning(ChatReasoning {
                scope_id: self.response_cache_scope_id.unwrap_or(0),
                model: self.model_id.clone(),
                provenance: self.reasoning_scope_fingerprint(),
                content: String::new(),
                details: reasoning_details,
            }));
        }

        if let Some(usage) = value.get("usageMetadata") {
            let prompt_tokens = usage
                .get("promptTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read = usage
                .get("cachedContentTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let candidates = usage
                .get("candidatesTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let thoughts = usage
                .get("thoughtsTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let uncached_input = prompt_tokens.saturating_sub(cache_read);
            let output_tokens = candidates.saturating_add(thoughts);
            if finish_reason.is_some() || !has_candidates {
                events.push(ProviderEvent::UsageBreakdown {
                    usage: UsageBreakdown {
                        uncached_input_tokens: uncached_input,
                        cache_write_tokens: 0,
                        cache_read_tokens: cache_read,
                        output_tokens,
                        reasoning_tokens: thoughts,
                        usage_unknown: false,
                    },
                });
                events.push(ProviderEvent::Usage {
                    input_tokens: prompt_tokens,
                    output_tokens,
                });
            } else {
                events.push(ProviderEvent::UsagePartial {
                    input_tokens: prompt_tokens,
                    output_tokens,
                    input_complete: false,
                    output_complete: false,
                });
            }
        }

        if let Some(reason) = finish_reason {
            let mapped = match reason {
                "STOP" if saw_tool_call => "tool_calls".to_owned(),
                "STOP" => "stop".to_owned(),
                "MAX_TOKENS" => "length".to_owned(),
                other => other.to_ascii_lowercase(),
            };
            events.push(ProviderEvent::Stopped { reason: mapped });
        }

        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_express_global_and_regional_urls() {
        let express =
            GoogleVertexAdapter::new("", "gemini-3.1-pro-preview", "AIza-test", Some("high"))
                .unwrap();
        assert_eq!(
            express.endpoint,
            "https://aiplatform.googleapis.com/v1/publishers/google/models/gemini-3.1-pro-preview:streamGenerateContent?alt=sse"
        );
        assert!(!express.needs_preflight());

        let global_adc = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-4-neon",
            "adc:my-proj:global",
            Some("xhigh"),
        )
        .unwrap();
        assert_eq!(
            global_adc.endpoint,
            "https://aiplatform.googleapis.com/v1/projects/my-proj/locations/global/publishers/google/models/gemini-4-neon:streamGenerateContent?alt=sse"
        );
        assert!(global_adc.needs_preflight());

        let regional_adc = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-2.5-pro",
            "adc:my-proj:us-central1",
            Some("medium"),
        )
        .unwrap();
        assert_eq!(
            regional_adc.endpoint,
            "https://us-central1-aiplatform.googleapis.com/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn request_builder_handles_system_images_const_tools_merged_results_and_signatures() {
        let adapter = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-3.1-pro-preview",
            "test-key",
            Some("high"),
        )
        .unwrap()
        .with_system_prompt("Be concise.")
        .with_response_cache_scope_id(42);

        let mut assistant = ProviderMessage::assistant(
            "",
            vec![
                super::super::ProviderToolCall {
                    id: "call/1".into(),
                    name: "read".into(),
                    arguments: r#"{"path":"a.rs"}"#.into(),
                },
                super::super::ProviderToolCall {
                    id: "call/2".into(),
                    name: "list".into(),
                    arguments: r#"{}"#.into(),
                },
            ],
        );
        assistant.chat_reasoning = Some(ChatReasoning {
            scope_id: 42,
            model: "gemini-3.1-pro-preview".into(),
            provenance: adapter.reasoning_scope_fingerprint(),
            content: String::new(),
            details: vec![
                json!({"type": "vertex_thought", "index": 0, "text": "plan", "signature": "sigT"}),
                json!({"type": "vertex_call_sig", "id": "call/1", "signature": "sigC"}),
            ],
        });

        let mut user = ProviderMessage::user("look");
        user.content_blocks = vec![
            ProviderContentBlock::text("look"),
            ProviderContentBlock::image("image/png", "AA=="),
        ];

        let t1 = ProviderMessage::tool("read", "call/1", "fn main() {}");
        let t2 = ProviderMessage::tool("list", "call/2", "a.rs");

        let tools = vec![json!({
            "name": "read",
            "description": "Read a file",
            "input_schema": {
                "type": "object",
                "properties": {
                    "mode": { "const": "fast" }
                }
            }
        })];

        let req = adapter.build_messages_request_with_tools(&[user, assistant, t1, t2], &tools);
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "Be concise.");
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "HIGH"
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["properties"]
                ["mode"]["enum"],
            json!(["fast"])
        );
        let contents = body["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 3, "two tool results must merge into one user turn");
        assert_eq!(contents[0]["parts"][1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(contents[1]["parts"][0]["thought"], true);
        assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "sigT");
        assert_eq!(contents[1]["parts"][1]["thoughtSignature"], "sigC");
        assert_eq!(contents[1]["parts"][1]["functionCall"]["id"], "call_1");
        assert_eq!(contents[2]["parts"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn parses_thinking_text_tool_call_partial_and_terminal_usage() {
        let adapter = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-4-neon",
            "test-key",
            Some("xhigh"),
        )
        .unwrap();

        let mid = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "hmm", "thoughtSignature": "sig1" },
                        { "text": "hi" }
                    ]
                }
            }],
            "usageMetadata": { "promptTokenCount": 100, "candidatesTokenCount": 10, "thoughtsTokenCount": 5 }
        });
        let mid_events = adapter.parse_event(&mid).unwrap();
        assert!(mid_events.iter().any(|e| matches!(e, ProviderEvent::ReasoningDelta(t) if t == "hmm")));
        assert!(mid_events.iter().any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "hi")));
        assert!(mid_events.iter().any(|e| matches!(e, ProviderEvent::UsagePartial { .. })));
        assert!(!mid_events.iter().any(|e| matches!(e, ProviderEvent::Usage { .. })));

        let end = json!({
            "candidates": [{
                "finishReason": "STOP",
                "content": {
                    "parts": [
                        { "functionCall": { "id": "fc1", "name": "read", "args": {"path": "x"} }, "thoughtSignature": "sig2" }
                    ]
                }
            }],
            "usageMetadata": { "promptTokenCount": 100, "cachedContentTokenCount": 40, "candidatesTokenCount": 12, "thoughtsTokenCount": 8 }
        });
        let end_events = adapter.parse_event(&end).unwrap();
        assert!(adapter.closing_tool_choice().is_none());
        assert!(end_events.iter().any(|e| matches!(
            e,
            ProviderEvent::ToolCallDelta { id: Some(id), name: Some(name), .. }
                if id == "fc1" && name == "read"
        )));
        assert!(end_events.iter().any(|e| matches!(e, ProviderEvent::Usage { input_tokens: 100, output_tokens: 20 })));
        assert!(end_events.iter().any(|e| matches!(e, ProviderEvent::UsageBreakdown { usage } if usage.uncached_input_tokens == 60 && usage.cache_read_tokens == 40 && usage.reasoning_tokens == 8)));
        assert!(end_events.iter().any(|e| matches!(e, ProviderEvent::Stopped { reason } if reason == "tool_calls")));
    }

    #[test]
    fn harden_compaction_request_rewrites_vertex_system_instruction_and_output_limit() {
        let adapter = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-4-neon",
            "test-key",
            Some("high"),
        )
        .unwrap()
        .with_system_prompt("Original system prompt.");
        let req = adapter.build_messages_request(&[ProviderMessage::user("summarize")]);
        let hardened = super::super::harden_compaction_request(req, &adapter).unwrap();
        let mut body: Value = serde_json::from_str(&hardened.body).unwrap();
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            super::super::SUMMARIZATION_SYSTEM_PROMPT
        );
        assert!(super::super::rewrite_output_limits(&mut body, |current| {
            (current > 2_048).then_some(2_048)
        }));
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 2_048);
    }

    #[test]
    fn gemini_25_uses_thinking_budget() {
        let cfg = build_thinking_config("gemini-2.5-pro", Some("high")).unwrap();
        assert_eq!(cfg["thinkingBudget"], 32768);
        assert_eq!(cfg["includeThoughts"], true);
        let off = build_thinking_config("gemini-2.5-flash", Some("off")).unwrap();
        assert_eq!(off["thinkingBudget"], 0);
    }

    #[test]
    fn user_content_and_image_block_are_both_serialized() {
        let adapter = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-3.1-pro-preview",
            "test-key",
            Some("high"),
        )
        .unwrap();
        let user = ProviderMessage::user("describe")
            .with_content_blocks(vec![ProviderContentBlock::image("image/png", "AA==")]);
        let req = adapter.build_messages_request(&[user]);
        let body: Value = serde_json::from_str(&req.body).unwrap();
        let parts = body["contents"][0]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["text"], "describe");
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["inlineData"]["data"], "AA==");
    }

    #[test]
    fn usage_only_trailing_chunk_emits_breakdown_and_usage_preserving_cache_read() {
        let adapter = GoogleVertexAdapter::new(
            VERTEX_DEFAULT_BASE_URL,
            "gemini-4-neon",
            "test-key",
            Some("xhigh"),
        )
        .unwrap();
        let trailing = json!({
            "usageMetadata": {
                "promptTokenCount": 100,
                "cachedContentTokenCount": 40,
                "candidatesTokenCount": 12,
                "thoughtsTokenCount": 8
            }
        });
        let events = adapter.parse_event(&trailing).unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderEvent::UsageBreakdown { usage }
                if usage.uncached_input_tokens == 60
                    && usage.cache_read_tokens == 40
                    && usage.output_tokens == 20
                    && usage.reasoning_tokens == 8
                    && !usage.usage_unknown
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderEvent::Usage {
                input_tokens: 100,
                output_tokens: 20
            }
        )));
        assert!(!events
            .iter()
            .any(|e| matches!(e, ProviderEvent::UsagePartial { .. })));
    }

    #[test]
    fn rewrite_vertex_model_url_and_thinking_config_switch_families() {
        let url = "https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google/models/gemini-4-neon:streamGenerateContent?alt=sse";
        assert_eq!(
            rewrite_vertex_model_url(url, "gemini-2.5-pro").as_deref(),
            Some("https://us-central1-aiplatform.googleapis.com/v1/projects/p/locations/us-central1/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
        );
        assert!(rewrite_vertex_model_url("https://example.com/no-model", "gemini-2.5-pro").is_none());

        let mut to_budget = json!({
            "generationConfig": { "thinkingConfig": { "includeThoughts": true, "thinkingLevel": "HIGH" } }
        });
        assert!(rewrite_vertex_thinking_config(&mut to_budget, "gemini-2.5-pro"));
        assert_eq!(to_budget["generationConfig"]["thinkingConfig"]["thinkingBudget"], 32768);
        assert!(to_budget["generationConfig"]["thinkingConfig"].get("thinkingLevel").is_none());

        let mut to_level = json!({
            "generationConfig": { "thinkingConfig": { "includeThoughts": true, "thinkingBudget": 2048 } }
        });
        assert!(rewrite_vertex_thinking_config(&mut to_level, "gemini-3.5-flash-lite"));
        assert_eq!(to_level["generationConfig"]["thinkingConfig"]["thinkingLevel"], "LOW");
        assert!(to_level["generationConfig"]["thinkingConfig"].get("thinkingBudget").is_none());

        let mut budget_off = json!({
            "generationConfig": { "thinkingConfig": { "thinkingBudget": 0 } }
        });
        assert!(rewrite_vertex_thinking_config(&mut budget_off, "gemini-3.5-flash-lite"));
        assert!(budget_off["generationConfig"].get("thinkingConfig").is_none());

        let mut xhigh_clamp = json!({
            "generationConfig": { "thinkingConfig": { "includeThoughts": true, "thinkingLevel": "XHIGH" } }
        });
        assert!(rewrite_vertex_thinking_config(&mut xhigh_clamp, "gemini-3.5-flash-lite"));
        assert_eq!(xhigh_clamp["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");
    }
}
