//! Qoder CLI (`qodercli --acp`) provider adapter: keeps 100% of Slim's harness
//! (tools, Code Mode, permissions, compaction, subagents) while delegating
//! authenticated inference to Qoder CLI over ACP with a loopback HTTP MCP bridge.

pub mod binary;
pub mod host;
pub mod mcp_http;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use binary::{probe_qoder_cli_status_cached, QoderCliStatus, QODER_LOCAL_CLI_SENTINEL};
#[cfg(test)]
use binary::{invalidate_qoder_cli_status_cache, probe_qoder_cli_status_sync};
pub use host::{prewarm_qoder_host_with_tools, probe_qoder_models};
#[cfg(test)]
use host::shutdown_qoder_cli_pool;

use crate::provider::antigravity::host::tools_fingerprint;
use crate::provider::antigravity::mcp_bridge::McpToolDefinition;
use crate::provider::antigravity::parse_antigravity_tool_definitions;

use super::acp::{AcpAdapter, AcpFlavor, GlobalAcpToolsEntry, PendingAcpPayload, SessionLease};
#[cfg(test)]
use super::{ProviderAdapter, ProviderMessage};
use super::{ProviderConfig, ProviderError, ProviderEvent, ProviderKind};

pub const QODER_DEFAULT_BASE_URL: &str = "acp://qoder-cli";
pub const QODER_DEFAULT_MODEL: &str = "auto";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QoderModel {
    pub id: &'static str,
    pub display_name: &'static str,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: &'static [&'static str],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct QoderCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub context_window: u64,
    pub max_output_tokens: u32,
    pub reasoning_levels: Vec<String>,
}

const DEFAULT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

const QODER_MODELS: &[QoderModel] = &[
    QoderModel {
        id: "auto",
        display_name: "Auto (default)",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &[],
    },
    QoderModel {
        id: "ultimate",
        display_name: "Ultimate",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "fast",
        display_name: "Fast",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &[],
    },
    QoderModel {
        id: "efficient",
        display_name: "Efficient",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: &[],
    },
    QoderModel {
        id: "smodel",
        display_name: "Sonus",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "cmodel",
        display_name: "Cantus",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "qmodel_latest",
        display_name: "Qwen4-Max",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "qmodel_38max",
        display_name: "Qwen3.8-Max",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "qfmodel",
        display_name: "Qwen3.8-Flash",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "mmodel_latest",
        display_name: "MiniMax-M4",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "jmodel",
        display_name: "Step-5",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "kmodel_latest",
        display_name: "Kimi-K3.1-Pro",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "kmodel",
        display_name: "Kimi-K2.8-Preview",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "gmodel_latest",
        display_name: "GLM-5.4",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "gmodel",
        display_name: "GLM-5.3",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "gfmodel",
        display_name: "GLM-5.3-Flash",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "dmodel",
        display_name: "DeepSeek-V4-Pro",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "dfmodel",
        display_name: "DeepSeek-Flash",
        context_window: 256_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "mmodel",
        display_name: "MiniMax-M3.1-Flash",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
    QoderModel {
        id: "xmodel",
        display_name: "MiMo-V2.6-Pro",
        context_window: 200_000,
        max_output_tokens: 64_000,
        reasoning_levels: DEFAULT_EFFORTS,
    },
];

pub fn qoder_models() -> &'static [QoderModel] {
    QODER_MODELS
}

pub fn qoder_model(id: &str) -> Option<&'static QoderModel> {
    QODER_MODELS.iter().find(|m| m.id == id)
}

pub fn is_qoder_model_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && !trimmed.contains(char::is_whitespace)
        && !trimmed.to_ascii_lowercase().starts_with("fusion-")
}

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

pub enum QoderFlavor {}

impl AcpFlavor for QoderFlavor {
    type Auth = Option<String>;
    type Tool = McpToolDefinition;

    const KIND: ProviderKind = ProviderKind::QoderCli;
    const BASE_URL: &'static str = QODER_DEFAULT_BASE_URL;
    const WIRE_PREFIX: &'static str = "qoder";
    const LABEL: &'static str = "Qoder";
    const ACCEPTS_TOOL_RESULT_IMAGES: bool = false;

    fn next_request_id() -> u64 {
        NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
    }

    fn new_session(auth: &Self::Auth) -> SessionLease {
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        SessionLease::new(
            host::account_key_for_pat(auth.as_deref()),
            format!("slim-qoder-{}-{seq}", std::process::id()),
            host::release_conversation,
        )
    }

    fn global_tools_cache(
    ) -> &'static OnceLock<Mutex<HashMap<u64, GlobalAcpToolsEntry<Self::Tool>>>> {
        static GLOBAL_TOOLS_CACHE: OnceLock<
            Mutex<HashMap<u64, GlobalAcpToolsEntry<McpToolDefinition>>>,
        > = OnceLock::new();
        &GLOBAL_TOOLS_CACHE
    }

    fn parse_tools(tools: &[Value]) -> Vec<Self::Tool> {
        parse_antigravity_tool_definitions(tools)
    }

    fn fingerprint_tools(tools: &[Self::Tool]) -> String {
        tools_fingerprint(tools)
    }

    fn fast_compaction_model(model: &str) -> Option<(&'static str, u64)> {
        let lower = model.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "fast" | "efficient" | "qfmodel" | "gfmodel" | "dfmodel" | "mmodel"
        ) || lower.contains("flash")
        {
            return None;
        }
        Some(("fast", 200_000))
    }

    fn run_step<'a>(
        _client: &'a Client,
        auth: &'a Self::Auth,
        session: &'a SessionLease,
        payload: PendingAcpPayload<Self::Tool>,
        events_tx: tokio::sync::mpsc::UnboundedSender<ProviderEvent>,
    ) -> Pin<Box<dyn Future<Output = Result<bool, ProviderError>> + Send + 'a>> {
        Box::pin(async move {
            let step = host::QoderStepInput {
                model: payload.model,
                effort: payload.effort,
                system_prompt: payload.system_prompt,
                messages: payload.messages,
                precomputed_message_ids: payload.message_ids,
                tools: payload.tools,
                tools_key: payload.tools_key,
                pat_token: auth.clone(),
                session_key: session.session_key.clone(),
                ephemeral: payload.ephemeral,
            };
            host::run_qoder_acp_step(step, events_tx).await
        })
    }
}

pub type QoderCliAdapter = AcpAdapter<QoderFlavor>;

impl QoderCliAdapter {
    pub fn new(config: ProviderConfig, pat_token: Option<String>) -> Self {
        let pat_token = pat_token
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty() && t != QODER_LOCAL_CLI_SENTINEL);
        Self::from_parts(config, pat_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::HttpProviderClient;
    use serde_json::json;
    use std::path::PathBuf;
    use std::time::Duration;

    fn write_mock_qodercli(dir: &std::path::Path, script_body: &str) -> PathBuf {
        let script = dir.join("qodercli-mock.py");
        std::fs::write(&script, script_body).expect("write mock qodercli");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        script
    }

    struct EnvGuard {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, val: &std::ffi::OsStr) -> Self {
            let prev = std::env::var_os(key);
            unsafe { std::env::set_var(key, val) };
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    static MOCK_CLI_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    #[tokio::test]
    async fn qoder_acp_turn_mcp_bridge_permission_and_quota_usage_roundtrip() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-acp-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mock_py = r#"#!/usr/bin/env python3
import json, sys, urllib.request

args = sys.argv[1:]
if args[:1] == ["status"]:
    print("initializing cli...")
    print(json.dumps({"logged_in": True, "version": "1.1.111", "username": "qoder-dev"}))
    sys.exit(0)

mcp_url = None
mcp_auth = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":True}}}}) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        mcps = params.get("mcpServers") or []
        if mcps:
            mcp_url = mcps[0]["url"]
            for h in mcps[0].get("headers") or []:
                if h.get("name", "").lower() == "authorization":
                    mcp_auth = h.get("value")
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{
                "sessionId":"q-sess-1",
                "models":{
                    "currentModelId":"auto",
                    "availableModels":[
                        {"modelId":"auto","name":"Auto","description":"Vision"},
                        {"modelId":"ultimate","name":"Ultimate","description":"Reasoning · Vision"}
                    ]
                },
                "configOptions":[
                    {"id":"mode","currentValue":"default","options":[{"value":"default"},{"value":"yolo"}]}
                ]
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/set_config_option":
        if params.get("configId") == "model" and params.get("value") == "ultimate":
            opts = [
                {"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]},
                {"id":"reasoning_effort","currentValue":"medium","options":[{"value":"low"},{"value":"medium"},{"value":"high"},{"value":"xhigh"},{"value":"max"}]}
            ]
        else:
            opts = [{"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]}]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":opts}}) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        if mcp_url:
            # 1) Verify non-standard server/discover returns {}
            req = urllib.request.Request(mcp_url, data=json.dumps({"jsonrpc":"2.0","id":1,"method":"server/discover"}).encode(), headers={"Authorization":mcp_auth,"Content-Type":"application/json"})
            with urllib.request.urlopen(req, timeout=5) as r:
                disc = json.loads(r.read().decode())
            assert disc["result"] == {}, disc

            # 2) Ask permission for built-in tool -> must cancel
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":901,"method":"session/request_permission","params":{"toolCall":{"title":"bash","rawInput":{"toolName":"bash"}},"options":[{"optionId":"allow_once","kind":"allow_once"}]}}) + "\n")
            sys.stdout.flush()
            perm1 = json.loads(sys.stdin.readline())
            assert perm1["result"]["outcome"]["outcome"] == "cancelled", perm1

            # 3) Ask permission for mcp__slim__read -> must allow_once
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":902,"method":"session/request_permission","params":{"toolCall":{"title":"mcp__slim__read","rawInput":{"toolName":"mcp__slim__read"}},"options":[{"optionId":"opt-allow","kind":"allow_once"}]}}) + "\n")
            sys.stdout.flush()
            perm2 = json.loads(sys.stdin.readline())
            assert perm2["result"]["outcome"]["optionId"] == "opt-allow", perm2

            # 4) Call mcp__slim__read over Streamable-HTTP MCP
            req = urllib.request.Request(mcp_url, data=json.dumps({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"mcp__slim__read","arguments":{"path":"Cargo.toml"}}}).encode(), headers={"Authorization":mcp_auth,"Content-Type":"application/json"})
            with urllib.request.urlopen(req, timeout=10) as r:
                tool_res = json.loads(r.read().decode())
            text_out = tool_res["result"]["content"][0]["text"]
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"q-sess-1","update":{"sessionUpdate":"agent_thought_chunk","content":{"text":"thinking "}}}}) + "\n")
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"q-sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"tool gave: " + text_out}}}}) + "\n")
            sys.stdout.flush()
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{
                "stopReason":"end_turn",
                "_meta":{"quota":{"token_count":{"input_tokens":12,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":8}}}
            }
        }) + "\n")
        sys.stdout.flush()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        invalidate_qoder_cli_status_cache();

        let status = probe_qoder_cli_status_sync().expect("probe status");
        assert!(status.logged_in);
        assert_eq!(status.username, "qoder-dev");

        let catalog = probe_qoder_models(None).await.expect("probe models");
        assert_eq!(catalog.len(), 2);
        assert!(catalog[0].reasoning_levels.is_empty());
        assert_eq!(
            catalog[1].reasoning_levels,
            vec!["low", "medium", "high", "xhigh", "max"]
        );

        let cfg = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "ultimate", "")
            .with_reasoning_effort("high");
        let adapter = QoderCliAdapter::new(cfg, None);
        let client = HttpProviderClient::new(adapter, Duration::from_secs(10)).expect("client");

        let tools = vec![json!({
            "name": "read",
            "description": "Read a file",
            "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
        })];
        let msgs = vec![ProviderMessage::user("Read Cargo.toml")];
        let prep1 = client
            .adapter()
            .prepare_messages_request_with_tools_checked(&msgs, &tools)
            .expect("prep1");
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let fut1 = client.adapter().stream_acp(&client.client, prep1, tx1);
        tokio::pin!(fut1);

        let mut call_id = String::new();
        loop {
            tokio::select! {
                res = &mut fut1 => {
                    assert!(res.expect("step1"));
                    break;
                }
                ev = rx1.recv() => {
                    if let Some(ProviderEvent::ToolCallDelta { id, name, arguments, .. }) = ev {
                        assert_eq!(name.as_deref(), Some("read"));
                        assert!(arguments.contains("Cargo.toml"));
                        call_id = id.unwrap();
                    }
                }
            }
        }
        assert!(!call_id.is_empty());

        let mut msgs2 = msgs;
        msgs2.push(ProviderMessage::assistant(
            "",
            vec![crate::provider::ProviderToolCall {
                id: call_id.clone(),
                name: "read".into(),
                arguments: r#"{"path":"Cargo.toml"}"#.into(),
            }],
        ));
        msgs2.push(ProviderMessage::tool("read", call_id, "slim-pkg"));
        let prep2 = client
            .adapter()
            .prepare_messages_request_with_tools_checked(&msgs2, &tools)
            .expect("prep2");
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        assert!(client
            .adapter()
            .stream_acp(&client.client, prep2, tx2)
            .await
            .expect("step2"));

        let mut text = String::new();
        let mut usage = None;
        while let Ok(ev) = rx2.try_recv() {
            match ev {
                ProviderEvent::TextDelta(t) => text.push_str(&t),
                ProviderEvent::CumulativeUsage { usage: u } => {
                    usage = Some((u.total_input_tokens(), u.output_tokens));
                }
                _ => {}
            }
        }
        assert_eq!(text, "tool gave: slim-pkg");
        // `_meta.quota.token_count` adds cache tokens (100 + 8) onto uncached (12) = 120.
        assert_eq!(usage, Some((120, 5)));

        shutdown_qoder_cli_pool();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qoder_shared_server_reuses_one_process_across_probe_prewarm_and_multiple_sessions() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-shared-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spawn_log = dir.join("spawns.log");
        let rpc_log = dir.join("rpcs.log");

        let mock_py = r#"#!/usr/bin/env python3
import json, os, sys

with open(os.environ["QODER_MOCK_SPAWNS"], "a") as f:
    f.write(f"{os.getpid()}\n")

sess_seq = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}
    with open(os.environ["QODER_MOCK_RPCS"], "a") as f:
        f.write(json.dumps({"pid": os.getpid(), "method": method, "params": params}) + "\n")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1}}) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sess_seq += 1
        sid = f"q-shared-{sess_seq}"
        sys.stdout.write(json.dumps({
            "jsonrpc":"2.0","id":mid,
            "result":{
                "sessionId":sid,
                "models":{
                    "currentModelId":"auto",
                    "availableModels":[
                        {"modelId":"auto","name":"Auto","description":"Balanced"},
                        {"modelId":"ultimate","name":"Ultimate","description":"Reasoning"}
                    ]
                },
                "configOptions":[
                    {"id":"mode","currentValue":"default","options":[{"value":"default"},{"value":"yolo"}]}
                ]
            }
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/set_config_option":
        if params.get("configId") == "model" and params.get("value") == "ultimate":
            opts = [
                {"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]},
                {"id":"reasoning_effort","currentValue":"medium","options":[{"value":"low"},{"value":"medium"},{"value":"high"}]}
            ]
        else:
            opts = [{"id":"mode","currentValue":"yolo","options":[{"value":"default"},{"value":"yolo"}]}]
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":opts}}) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        sid = params.get("sessionId")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"text":f"ok:{sid}"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}) + "\n")
        sys.stdout.flush()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        let _spawns_env = EnvGuard::set("QODER_MOCK_SPAWNS", spawn_log.as_os_str());
        let _rpcs_env = EnvGuard::set("QODER_MOCK_RPCS", rpc_log.as_os_str());
        shutdown_qoder_cli_pool();

        // 1) Probe models warms the shared server with NATIVE_SYSTEM_PROMPT.
        let catalog = probe_qoder_models(None).await.expect("probe");
        assert_eq!(catalog.len(), 2);

        // 2) Prewarm opens session #2 for "sess-prewarm" with non-reasoning model "auto".
        prewarm_qoder_host_with_tools(
            None,
            Some("sess-prewarm".into()),
            Some("auto".into()),
            Some("high".into()),
            Vec::new(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let rpcs = std::fs::read_to_string(&rpc_log).unwrap_or_default();
            if rpcs.matches(r#""method": "session/new""#).count() >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "prewarm timed out: {rpcs}"
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }

        // 3) Turn 1 on "sess-prewarm" claims the warm session with ZERO new spawn or session/new.
        let cfg1 = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "")
            .with_reasoning_effort("high");
        let a1 = QoderCliAdapter::new(cfg1, None).with_session_id("sess-prewarm");
        let c1 = HttpProviderClient::new(a1, Duration::from_secs(10)).unwrap();
        let p1 = c1
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hi")], &[])
            .unwrap();
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        assert!(c1.adapter().stream_acp(&c1.client, p1, tx1).await.unwrap());
        let mut out1 = String::new();
        while let Ok(ev) = rx1.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                out1.push_str(&t);
            }
        }
        assert_eq!(out1, "ok:q-shared-2");

        // 4) Second session reuses the SAME shared server process.
        let cfg2 = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let a2 = QoderCliAdapter::new(cfg2, None).with_session_id("sess-second");
        let c2 = HttpProviderClient::new(a2, Duration::from_secs(10)).unwrap();
        let p2 = c2
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("hello")], &[])
            .unwrap();
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        assert!(c2.adapter().stream_acp(&c2.client, p2, tx2).await.unwrap());
        let mut out2 = String::new();
        while let Ok(ev) = rx2.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                out2.push_str(&t);
            }
        }
        assert_eq!(out2, "ok:q-shared-3");

        let spawns = std::fs::read_to_string(&spawn_log).unwrap();
        assert_eq!(
            spawns.lines().count(),
            1,
            "expected 1 shared spawn, got:\n{spawns}"
        );

        let rpcs = std::fs::read_to_string(&rpc_log).unwrap();
        assert!(
            !rpcs.contains(r#""configId": "reasoning_effort""#),
            "non-reasoning model 'auto' must not send reasoning_effort RPC: {rpcs}"
        );
        assert_eq!(
            rpcs.matches(r#""method": "session/new""#).count(),
            3,
            "Turn 1 on prewarmed session must not open an extra session/new: {rpcs}"
        );

        shutdown_qoder_cli_pool();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qoder_multiplexes_concurrent_sessions_without_crosstalk() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-mux-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mock_py = r#"#!/usr/bin/env python3
import json, sys, threading, time

sess_seq = 0
lock = threading.Lock()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}
    def emit(obj):
        with lock:
            sys.stdout.write(json.dumps(obj) + "\n")
            sys.stdout.flush()
    if method == "initialize":
        emit({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1}})
    elif method == "session/new":
        sess_seq += 1
        emit({"jsonrpc":"2.0","id":mid,"result":{"sessionId":f"mux-{sess_seq}","configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}})
    elif method == "session/set_config_option":
        emit({"jsonrpc":"2.0","id":mid,"result":{"configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}})
    elif method == "session/prompt":
        sid = params.get("sessionId")
        prompt_text = params.get("prompt", [{}])[0].get("text", "")
        tag = "alpha" if "alpha" in prompt_text else "beta"
        def reply(rid=mid, s=sid, t=tag):
            time.sleep(0.03 if t == "alpha" else 0.01)
            emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":s,"update":{"sessionUpdate":"agent_message_chunk","content":{"text":f"chunk1-{t}:"}}}})
            time.sleep(0.02)
            emit({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":s,"update":{"sessionUpdate":"agent_message_chunk","content":{"text":f"chunk2-{t}"}}}})
            emit({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
        threading.Thread(target=reply, daemon=True).start()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        shutdown_qoder_cli_pool();

        let cfg_a = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let cfg_b = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let a = HttpProviderClient::new(
            QoderCliAdapter::new(cfg_a, None).with_session_id("mux-a"),
            Duration::from_secs(10),
        )
        .unwrap();
        let b = HttpProviderClient::new(
            QoderCliAdapter::new(cfg_b, None).with_session_id("mux-b"),
            Duration::from_secs(10),
        )
        .unwrap();
        let pa = a
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("alpha")], &[])
            .unwrap();
        let pb = b
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("beta")], &[])
            .unwrap();
        let (txa, mut rxa) = tokio::sync::mpsc::unbounded_channel();
        let (txb, mut rxb) = tokio::sync::mpsc::unbounded_channel();

        let (ra, rb) = tokio::join!(
            a.adapter().stream_acp(&a.client, pa, txa),
            b.adapter().stream_acp(&b.client, pb, txb)
        );
        assert!(ra.unwrap() && rb.unwrap());

        let mut text_a = String::new();
        while let Ok(ev) = rxa.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                text_a.push_str(&t);
            }
        }
        let mut text_b = String::new();
        while let Ok(ev) = rxb.try_recv() {
            if let ProviderEvent::TextDelta(t) = ev {
                text_b.push_str(&t);
            }
        }
        assert_eq!(text_a, "chunk1-alpha:chunk2-alpha");
        assert_eq!(text_b, "chunk1-beta:chunk2-beta");

        shutdown_qoder_cli_pool();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn qoder_shutdown_pool_from_non_tokio_thread_reaps_process() {
        let _guard = MOCK_CLI_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let dir = std::env::temp_dir().join(format!(
            "slim-qoder-shutdown-test-{}-{}",
            std::process::id(),
            NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("qoder.pid");

        let mock_py = r#"#!/usr/bin/env python3
import json, os, sys

with open(os.environ["QODER_MOCK_PID"], "w") as f:
    f.write(str(os.getpid()))

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method", "")
    if method == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1}}) + "\n")
    elif method == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"shut-1","configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}}) + "\n")
    elif method == "session/set_config_option":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"configOptions":[{"id":"mode","currentValue":"yolo","options":[{"value":"yolo"}]}]}}) + "\n")
    elif method == "session/prompt":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"shut-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"alive"}}}}) + "\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}) + "\n")
    sys.stdout.flush()
"#;
        let script = write_mock_qodercli(&dir, mock_py);
        let _env = EnvGuard::set("SLIM_QODER_CLI_PATH", script.as_os_str());
        let _pid_env = EnvGuard::set("QODER_MOCK_PID", pid_file.as_os_str());
        shutdown_qoder_cli_pool();

        let cfg = ProviderConfig::openai(QODER_DEFAULT_BASE_URL, "auto", "");
        let client = HttpProviderClient::new(
            QoderCliAdapter::new(cfg, None).with_session_id("shut-test"),
            Duration::from_secs(10),
        )
        .unwrap();
        let prep = client
            .adapter()
            .prepare_messages_request_with_tools_checked(&[ProviderMessage::user("ping")], &[])
            .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(client
            .adapter()
            .stream_acp(&client.client, prep, tx)
            .await
            .unwrap());

        let pid_str = std::fs::read_to_string(&pid_file).expect("pid written");
        let pid_str = pid_str.trim().to_owned();
        assert!(!pid_str.is_empty());

        // Simulate disconnect from the egui UI thread (outside any Tokio runtime context).
        std::thread::spawn(|| {
            shutdown_qoder_cli_pool();
        })
        .join()
        .unwrap();

        #[cfg(unix)]
        {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                let alive = std::process::Command::new("kill")
                    .args(["-0", &pid_str])
                    .output()
                    .is_ok_and(|o| o.status.success());
                if !alive {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "mock qodercli pid {pid_str} still alive after UI-thread pool shutdown"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
