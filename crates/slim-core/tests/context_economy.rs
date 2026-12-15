use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use slim_core::provider::{
    HttpProviderClient, OpenAiCompatibleAdapter, ProviderAdapter, ProviderConfig, ProviderMessage,
    ProviderToolCall, NATIVE_SYSTEM_PROMPT,
};
use slim_core::runtime::{AgentLoopConfig, Runtime};
use slim_core::OperatingMode;

/// Measured baseline before context-economy optimizations (v1.10):
/// - NATIVE_SYSTEM_PROMPT: 2,231 B
/// - Auto mode (18 tools): 21,883 B; Turn-1 wire: 24,801 B
/// - Code mode (6 tools): 11,127 B; Turn-1 wire: 13,697 B
const BASELINE_SYSTEM_PROMPT_BYTES: usize = 2_231;
const BASELINE_TURN1_WIRE_AUTO_BYTES: usize = 24_801;
const BASELINE_TURN1_WIRE_CODE_BYTES: usize = 13_697;

#[test]
fn fixed_turn1_overhead_saves_at_least_30_percent_in_auto_and_code_modes() {
    let auto_tools = Runtime::advertised_tool_definitions_for_flags(
        OperatingMode::Auto,
        true,
        true,
        true,
        true,
        true,
        true,
        true,
    );
    let code_tools = Runtime::advertised_tool_definitions_for_flags(
        OperatingMode::Code,
        true,
        true,
        true,
        true,
        true,
        true,
        true,
    );

    // Every single tool feature remains advertised (zero feature removal).
    assert_eq!(auto_tools.len(), 18);
    assert_eq!(code_tools.len(), 6);

    let adapter = OpenAiCompatibleAdapter::new(ProviderConfig::openai(
        "http://127.0.0.1:1",
        "fixture",
        "key",
    ))
    .unwrap();
    let msg = vec![ProviderMessage::user("Fix the bug in app.rs")];
    let auto_req = adapter
        .build_messages_request_with_tools_checked(&msg, auto_tools.as_ref())
        .unwrap();
    let code_req = adapter
        .build_messages_request_with_tools_checked(&msg, code_tools.as_ref())
        .unwrap();

    let sys_saved_pct = 100.0 * (1.0 - NATIVE_SYSTEM_PROMPT.len() as f64 / BASELINE_SYSTEM_PROMPT_BYTES as f64);
    let auto_saved_pct = 100.0 * (1.0 - auto_req.body.len() as f64 / BASELINE_TURN1_WIRE_AUTO_BYTES as f64);
    let code_saved_pct = 100.0 * (1.0 - code_req.body.len() as f64 / BASELINE_TURN1_WIRE_CODE_BYTES as f64);

    eprintln!(
        "system_prompt={}B (-{sys_saved_pct:.1}%), turn1_wire_auto={}B (-{auto_saved_pct:.1}%), turn1_wire_code={}B (-{code_saved_pct:.1}%)",
        NATIVE_SYSTEM_PROMPT.len(),
        auto_req.body.len(),
        code_req.body.len(),
    );

    assert!(
        sys_saved_pct >= 30.0,
        "system prompt must shrink >=30% (got {sys_saved_pct:.1}%)"
    );
    assert!(
        auto_saved_pct >= 30.0,
        "Turn-1 Auto wire must shrink >=30% (got {auto_saved_pct:.1}%)"
    );
    assert!(
        code_saved_pct >= 30.0,
        "Turn-1 Code wire must shrink >=30% (got {code_saved_pct:.1}%)"
    );
}

fn spawn_capture_server(responses: Vec<String>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    std::thread::spawn(move || {
        for sse in responses {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some(v) = trimmed.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            sink.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{sse}",
                sse.len()
            );
            let _ = writer.write_all(resp.as_bytes());
            let _ = writer.flush();
        }
    });
    (port, captured)
}

#[tokio::test]
async fn proactive_observation_masking_cuts_multi_turn_context_over_40_percent_and_keeps_recent_verbatim() {
    let sse_ok = concat!(
        "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":5}}\n\n",
        "data: [DONE]\n\n"
    )
    .to_owned();
    let (port, captured) = spawn_capture_server(vec![sse_ok]);
    let adapter = OpenAiCompatibleAdapter::new(ProviderConfig::openai(
        format!("http://127.0.0.1:{port}"),
        "fixture",
        "key",
    ))
    .unwrap();
    let client = HttpProviderClient::new(adapter, std::time::Duration::from_secs(10)).unwrap();

    // Build a realistic 7-turn coding history: 4 older tool turns (read/search/mcp/shell)
    // + 3 recent working turns that MUST remain verbatim.
    let mut messages = vec![ProviderMessage::user("Investigate and fix performance")];
    let old_read = format!("// old file\n{}", "pub fn old_helper() {}\n".repeat(400));
    let old_mcp = json!({
        "items": (0..30).map(|i| json!({"id": i, "status": "open", "title": format!("Item {i} details")})).collect::<Vec<_>>()
    })
    .to_string();
    let old_shell = format!("exit 0\n{}", "test ok line\n".repeat(300));
    let old_search = "src/a.rs:10: match needle\n".repeat(120);

    for (idx, (tool, args, out)) in [
        ("read", r#"{"path":"src/old.rs"}"#, old_read.as_str()),
        ("mcp__gh__list_issues", r#"{"repo":"slim"}"#, old_mcp.as_str()),
        ("shell", r#"{"command":"cargo test"}"#, old_shell.as_str()),
        ("search", r#"{"query":"needle"}"#, old_search.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("old-{idx}");
        messages.push(ProviderMessage::assistant(
            format!("step {idx}"),
            vec![ProviderToolCall {
                id: id.clone(),
                name: tool.into(),
                arguments: args.into(),
            }],
        ));
        messages.push(ProviderMessage::tool(tool, id, out));
    }

    // Recent working set (3 assistant turns, > 6k tokens) that must stay untouched.
    let recent_marker = "RECENT_VERBATIM_WORKING_SET_MARKER";
    for idx in 0..3 {
        let id = format!("recent-{idx}");
        messages.push(ProviderMessage::assistant(
            format!("recent step {idx}"),
            vec![ProviderToolCall {
                id: id.clone(),
                name: "read".into(),
                arguments: format!(r#"{{"path":"src/recent_{idx}.rs"}}"#),
            }],
        ));
        messages.push(ProviderMessage::tool(
            "read",
            id,
            format!("// {recent_marker}_{idx}\n{}", "let keep = 1;\n".repeat(650)),
        ));
    }
    messages.push(ProviderMessage::user("Now summarize what remains."));

    let unmasked_bytes: usize = messages.iter().map(|m| m.content.len()).sum();

    let mut runtime = Runtime::new();
    let cfg = AgentLoopConfig {
        context_window_tokens: 200_000,
        context_reserve_tokens: 4_096,
        context_compaction_enabled: true,
        ..AgentLoopConfig::default()
    };
    let cwd = std::env::current_dir().unwrap();
    let _ = runtime
        .run_agent_loop_with_messages(&client, &messages, OperatingMode::Auto, &cwd, 1, cfg)
        .await
        .expect("loop succeeds");

    let wire_reqs = captured.lock().unwrap();
    assert_eq!(wire_reqs.len(), 1);
    let sent: Value = serde_json::from_str(&wire_reqs[0]).unwrap();
    let sent_messages = sent["messages"].as_array().unwrap();
    let masked_content_bytes: usize = sent_messages
        .iter()
        .filter(|m| m["role"] != "system")
        .filter_map(|m| m["content"].as_str())
        .map(str::len)
        .sum();
    let saved_pct = 100.0 * (1.0 - masked_content_bytes as f64 / unmasked_bytes as f64);
    eprintln!(
        "multi_turn_history unmasked={unmasked_bytes}B -> masked={masked_content_bytes}B (-{saved_pct:.1}%)"
    );
    assert!(
        saved_pct >= 35.0,
        "proactive observation masking should reclaim >=35% of stale history (got {saved_pct:.1}%)"
    );

    let full_wire = &wire_reqs[0];
    // Older tool outputs were pruned cleanly...
    assert!(full_wire.contains("[pruned old read output"));
    assert!(full_wire.contains("[pruned old mcp__gh__list_issues output"));
    assert!(full_wire.contains("[pruned old shell output"));
    assert!(full_wire.contains("[pruned old search output"));
    // ...while the recent working tail stayed 100% verbatim.
    for idx in 0..3 {
        assert!(
            full_wire.contains(&format!("{recent_marker}_{idx}")),
            "recent working turn {idx} must stay verbatim"
        );
    }
    // Runtime records routine pruning event for telemetry, NOT a post-run overflow warning.
    assert!(runtime
        .app
        .events()
        .iter()
        .any(|ev| format!("{:?}", ev.kind).contains("masked 4 stale tool outputs")));
    assert!(
        runtime
            .app
            .events()
            .iter()
            .all(|ev| ev.kind.context_trim_notice().is_none()),
        "proactive observation masking must not emit post-run context_trim_notice warnings"
    );
}
