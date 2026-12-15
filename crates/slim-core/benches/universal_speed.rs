//! Cross-provider universal speed benchmark for Slim.
//!
//! Measures end-to-end provider-agnostic Slim performance across:
//! 1. Cold workspace project indexing + trigram warm-up
//! 2. Search (indexed single/multi-pattern hit, indexed zero-hit miss, cold unindexed)
//! 3. Edit (`patch` + `write`) + `workspace_tree_digest` (edit -> validate cycle)
//! 4. Shell execution (short command direct latency)
//! 5. Checkpoint capture on unchanged workspace turns
//! 6. SSE hot-path parsing (mixed text + tool_call args + reasoning deltas across Responses & Chat)
//! 7. Full end-to-end multi-turn `AgentLoop` over loopback HTTP SSE (OpenAI Chat & Anthropic wires)

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use slim_core::checkpoint::capture_turn_checkpoint;
use slim_core::project_index;
use slim_core::provider::OpenAiCodexAdapter;
use slim_core::tools::ToolRegistry;
use slim_core::{
    AgentLoopConfig, AnthropicAdapter, HttpProviderClient, OpenAiCompatibleAdapter, OperatingMode,
    ProviderAdapter, ProviderConfig, Runtime,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn median_ms(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn create_synthetic_repo(root: &Path, file_count: usize, init_git: bool) {
    fs::create_dir_all(root.join("src")).expect("create src");
    for d in 0..12 {
        fs::create_dir_all(root.join(format!("src/pkg_{d:02}"))).expect("create pkg dir");
    }
    for i in 0..file_count {
        let dir = i % 12;
        let path = root.join(format!("src/pkg_{dir:02}/mod_{i:04}.rs"));
        let mut content = format!(
            "// Synthetic module {i}\npub struct Module{i} {{\n    pub id: usize,\n    pub tag: &'static str,\n}}\n\nimpl Module{i} {{\n    pub fn compute(&self, x: usize) -> usize {{\n        x.wrapping_mul({i}).wrapping_add(self.id)\n    }}\n}}\n",
        );
        if i == 42 {
            content.push_str(
                "\npub fn target_symbol_alpha(val: usize) -> usize {\n    val + 100\n}\n",
            );
        }
        if i == 177 {
            content.push_str(
                "\npub fn target_symbol_beta(val: usize) -> usize {\n    val * 2\n}\n",
            );
        }
        if i == 512 {
            content.push_str(
                "\npub fn target_symbol_gamma(val: usize) -> usize {\n    val ^ 0x55\n}\n",
            );
        }
        // Pad files realistically (~1.5 KB each)
        for line in 0..24 {
            content.push_str(&format!(
                "pub const LINE_{i}_{line}: &str = \"payload_data_segment_{i}_{line}_for_search_benchmark\";\n"
            ));
        }
        fs::write(&path, content).expect("write synthetic module");
    }
    if init_git {
        let _ = Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status();
        let _ = Command::new("git")
            .args(["config", "user.email", "bench@slim.local"])
            .current_dir(root)
            .status();
        let _ = Command::new("git")
            .args(["config", "user.name", "Slim Bench"])
            .current_dir(root)
            .status();
        let _ = Command::new("git")
            .args(["add", "-A"])
            .current_dir(root)
            .status();
        let _ = Command::new("git")
            .args(["commit", "-q", "-m", "initial"])
            .current_dir(root)
            .status();
    }
}

fn bench_cold_index_and_tools(repo: &Path) -> Vec<(&'static str, f64)> {
    let mut results = Vec::new();
    let tools = ToolRegistry::default();

    // 1. Cold workspace index + trigram warm-up
    let t0 = Instant::now();
    let daemon = project_index::for_workspace(repo).expect("for_workspace");
    // Wait until trigram index finishes warming (poll with 1ms granularity)
    let deadline = Instant::now() + Duration::from_secs(15);
    while daemon.search_candidates("target_symbol_alpha").is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    let cold_index_ms = t0.elapsed().as_secs_f64() * 1000.0;
    results.push(("project_index_cold_1200f_ms", cold_index_ms));

    // 2. Search indexed single-pattern hit (fresh ToolRegistry per iter to avoid ObservedWorkspace memo)
    let mut samples = Vec::new();
    for _ in 0..9 {
        let fresh_tools = ToolRegistry::default();
        let start = Instant::now();
        let res = fresh_tools.execute(
            OperatingMode::Auto,
            repo,
            "search",
            r#"{"query":"target_symbol_alpha"}"#,
        );
        assert!(res.success && res.output.contains("target_symbol_alpha"), "search hit failed: {}", res.output);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("search_indexed_hit_1p_ms", median_ms(samples)));

    // 3. Search indexed multi-pattern hit (6 patterns)
    let mut samples = Vec::new();
    for _ in 0..9 {
        let fresh_tools = ToolRegistry::default();
        let start = Instant::now();
        let res = fresh_tools.execute(
            OperatingMode::Auto,
            repo,
            "search",
            r#"{"patterns":["target_symbol_alpha","target_symbol_beta","target_symbol_gamma","Module42","Module512","payload_data_segment_999_10"]}"#,
        );
        assert!(res.success && res.output.contains("target_symbol_alpha"), "search multi failed: {}", res.output);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("search_indexed_hit_6p_ms", median_ms(samples)));

    // 4. Search indexed zero-hit miss (triggers find_case_variants!)
    let mut samples = Vec::new();
    for _ in 0..5 {
        let fresh_tools = ToolRegistry::default();
        let start = Instant::now();
        let res = fresh_tools.execute(
            OperatingMode::Auto,
            repo,
            "search",
            r#"{"query":"NonExistentTargetSymbolZzz999"}"#,
        );
        assert!(res.success);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("search_indexed_miss_ms", median_ms(samples)));

    // 5. Cold unindexed search on a fresh 600-file repo
    let cold_dir = std::env::temp_dir().join(format!(
        "slim-bench-cold-search-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&cold_dir);
    create_synthetic_repo(&cold_dir, 600, false);
    let mut samples = Vec::new();
    for _ in 0..5 {
        let fresh_tools = ToolRegistry::default();
        let start = Instant::now();
        let res = fresh_tools.execute(
            OperatingMode::Auto,
            &cold_dir,
            "search",
            r#"{"patterns":["target_symbol_alpha","target_symbol_beta","target_symbol_gamma","payload_data_segment_500_12"]}"#,
        );
        assert!(res.success && res.output.contains("target_symbol_alpha"));
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("search_cold_unindexed_600f_ms", median_ms(samples)));
    let _ = fs::remove_dir_all(&cold_dir);

    // 6. Edit (patch + write) + workspace_tree_digest (edit -> validate cycle)
    // Warm tree digest once first
    let _ = daemon.workspace_tree_digest();
    let target_rel = "src/pkg_06/mod_0042.rs";
    let mut edit_samples = Vec::new();
    let mut digest_samples = Vec::new();
    for iter in 0..9 {
        let old_marker = if iter == 0 {
            "val + 100".to_string()
        } else {
            format!("val + {}", 100 + iter)
        };
        let new_marker = format!("val + {}", 100 + iter + 1);
        let args = serde_json::json!({
            "path": target_rel,
            "expected": old_marker,
            "replacement": new_marker,
        })
        .to_string();

        let t_edit = Instant::now();
        let res = tools.execute(OperatingMode::Auto, repo, "patch", &args);
        assert!(res.success, "patch failed: {}", res.output);
        edit_samples.push(t_edit.elapsed().as_secs_f64() * 1000.0);

        let t_digest = Instant::now();
        let digest = daemon.workspace_tree_digest();
        assert!(digest.is_some());
        digest_samples.push(t_digest.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("patch_single_file_ms", median_ms(edit_samples)));
    results.push(("workspace_tree_digest_after_edit_ms", median_ms(digest_samples)));

    // 7. Short shell command
    let mut shell_samples = Vec::new();
    for _ in 0..9 {
        let start = Instant::now();
        let res = tools.execute(
            OperatingMode::Auto,
            repo,
            "shell",
            r#"{"command":"git status --porcelain"}"#,
        );
        assert!(res.success, "shell failed: {}", res.output);
        shell_samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("shell_git_status_ms", median_ms(shell_samples)));

    // 8. Checkpoint capture on consecutive unchanged turns
    let _ = capture_turn_checkpoint(repo, "bench-ckpt", 1).expect("warm checkpoint");
    let mut ckpt_samples = Vec::new();
    for seq in 2..=6 {
        let start = Instant::now();
        let ckpt = capture_turn_checkpoint(repo, "bench-ckpt", seq).expect("checkpoint");
        std::hint::black_box(ckpt);
        ckpt_samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("checkpoint_unchanged_turn_ms", median_ms(ckpt_samples)));

    results
}

fn bench_sse_hot_parsers() -> Vec<(&'static str, f64)> {
    let mut results = Vec::new();

    // Responses wire (Codex / xAI / OpenAI Responses)
    let codex_cfg = ProviderConfig::openai_codex(
        "http://127.0.0.1:9/v1/responses",
        "gpt-5.4",
        "bench-token",
        "bench-acct",
    );
    let codex = OpenAiCodexAdapter::new(codex_cfg).expect("codex adapter");
    let responses_frames: Vec<String> = (0..3_000)
        .map(|i| match i % 3 {
            0 => format!(r#"{{"type":"response.output_text.delta","delta":"token_{i} "}}"#),
            1 => format!(
                r#"{{"type":"response.function_call_arguments.delta","item_id":"fc_1","output_index":0,"delta":"\"arg_{i}\":true,"}}"#
            ),
            _ => format!(
                r#"{{"type":"response.reasoning_summary_text.delta","delta":"thought_{i} "}}"#
            ),
        })
        .collect();

    let mut samples = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        let mut count = 0usize;
        for frame in &responses_frames {
            let events = if let Some(ev) = codex.parse_hot_event(frame) {
                ev
            } else {
                let v: serde_json::Value = serde_json::from_str(frame).unwrap();
                codex.parse_event(&v).unwrap()
            };
            count += events.len();
        }
        std::hint::black_box(count);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("sse_parse_3k_responses_mixed_ms", median_ms(samples)));

    // Chat wire (OpenAI-compatible / OpenCode / xAI Chat / ClinePass / OpenDesign)
    let chat_cfg = ProviderConfig::openai(
        "http://127.0.0.1:9/v1/chat/completions",
        "gpt-4.1",
        "bench-key",
    );
    let chat = OpenAiCompatibleAdapter::new(chat_cfg).expect("chat adapter");
    let chat_frames: Vec<String> = (0..3_000)
        .map(|i| match i % 3 {
            0 => format!(r#"{{"choices":[{{"index":0,"delta":{{"content":"token_{i} "}}}}]}}"#),
            1 => format!(
                r#"{{"choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":0,"function":{{"arguments":"\"k{i}\":1,"}}}}]}}}}]}}"#
            ),
            _ => format!(
                r#"{{"choices":[{{"index":0,"delta":{{"reasoning_content":"step_{i} "}}}}]}}"#
            ),
        })
        .collect();

    let mut samples = Vec::new();
    for _ in 0..7 {
        let start = Instant::now();
        let mut count = 0usize;
        for frame in &chat_frames {
            let events = if let Some(ev) = chat.parse_hot_event(frame) {
                ev
            } else {
                let v: serde_json::Value = serde_json::from_str(frame).unwrap();
                chat.parse_event(&v).unwrap()
            };
            count += events.len();
        }
        std::hint::black_box(count);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    results.push(("sse_parse_3k_chat_mixed_ms", median_ms(samples)));

    results
}

fn chat_tool_call_sse(calls: &[(&str, &str, &str)]) -> Vec<String> {
    let mut chunks = Vec::new();
    for (idx, (id, name, args)) in calls.iter().enumerate() {
        let head = serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": idx,
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": "" }
                    }]
                }
            }]
        });
        chunks.push(format!("data: {head}\n\n"));
        // Split arguments into 2 chunks to exercise streaming speculation
        let mid = args.len() / 2;
        let mid = args
            .char_indices()
            .map(|(i, _)| i)
            .find(|&i| i >= mid)
            .unwrap_or(args.len());
        for part in [&args[..mid], &args[mid..]] {
            if !part.is_empty() {
                let delta = serde_json::json!({
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "tool_calls": [{
                                "index": idx,
                                "function": { "arguments": part }
                            }]
                        }
                    }]
                });
                chunks.push(format!("data: {delta}\n\n"));
            }
        }
    }
    chunks.push(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":40}}\n\n".to_string(),
    );
    chunks.push("data: [DONE]\n\n".to_string());
    chunks
}

fn anthropic_tool_call_sse(calls: &[(&str, &str, &str)]) -> Vec<String> {
    let mut chunks = Vec::new();
    chunks.push(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":120,\"output_tokens\":1}}}\n\n".to_string(),
    );
    for (idx, (id, name, args)) in calls.iter().enumerate() {
        let start = serde_json::json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} }
        });
        chunks.push(format!("event: content_block_start\ndata: {start}\n\n"));
        let mid = args.len() / 2;
        let mid = args
            .char_indices()
            .map(|(i, _)| i)
            .find(|&i| i >= mid)
            .unwrap_or(args.len());
        for part in [&args[..mid], &args[mid..]] {
            if !part.is_empty() {
                let delta = serde_json::json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": { "type": "input_json_delta", "partial_json": part }
                });
                chunks.push(format!("event: content_block_delta\ndata: {delta}\n\n"));
            }
        }
        let stop = serde_json::json!({ "type": "content_block_stop", "index": idx });
        chunks.push(format!("event: content_block_stop\ndata: {stop}\n\n"));
    }
    chunks.push(
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":40}}\n\n".to_string(),
    );
    chunks.push("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string());
    chunks
}

async fn spawn_mock_sse_server(turns: Vec<Vec<String>>, chunk_delay: Duration) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let turns = Arc::new(turns);
    let idx = Arc::new(AtomicUsize::new(0));
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let turns = Arc::clone(&turns);
            let idx = Arc::clone(&idx);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                // Read HTTP request headers + body (drain briefly)
                let mut total = 0usize;
                let mut content_len = 0usize;
                let mut header_end = None;
                loop {
                    let n = match stream.read(&mut buf[total..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    total += n;
                    if header_end.is_none() {
                        if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdrs = String::from_utf8_lossy(&buf[..pos]);
                            for line in hdrs.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(hend) = header_end {
                        if total >= hend + content_len {
                            break;
                        }
                    }
                    if total == buf.len() {
                        buf.resize(buf.len() * 2, 0);
                    }
                }
                let turn_i = idx.fetch_add(1, Ordering::SeqCst);
                let chunks = turns
                    .get(turn_i)
                    .or_else(|| turns.last())
                    .cloned()
                    .unwrap_or_default();
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                if stream.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                for chunk in chunks {
                    if !chunk_delay.is_zero() {
                        tokio::time::sleep(chunk_delay).await;
                    }
                    if stream.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                    let _ = stream.flush().await;
                }
            });
        }
    });
    (format!("http://{addr}"), handle)
}

async fn run_e2e_multiturn_chat(repo: &Path, chunk_delay: Duration) -> f64 {
    let t1 = chat_tool_call_sse(&[
        ("c1", "shell", r#"{"command":"git status --porcelain"}"#),
        ("c2", "shell", r#"{"command":"git log -n 5 --oneline"}"#),
        ("c3", "search", r#"{"query":"target_symbol_alpha"}"#),
        ("c4", "read", r#"{"path":"src/pkg_06/mod_0042.rs","start_line":1,"limit":40}"#),
    ]);
    let t2 = chat_tool_call_sse(&[
        ("c5", "search", r#"{"query":"NonExistentVariantCase999"}"#),
        ("c6", "shell", r#"{"command":"wc -l src/pkg_06/mod_0042.rs"}"#),
        ("c7", "search", r#"{"patterns":["target_symbol_beta","target_symbol_gamma"]}"#),
    ]);
    let t3 = vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"All checks complete.\"}}]}\n\n".to_string(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":10}}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ];

    let (base_url, server) = spawn_mock_sse_server(vec![t1, t2, t3], chunk_delay).await;
    let cfg = ProviderConfig::openai(
        format!("{base_url}/v1/chat/completions"),
        "gpt-4.1",
        "bench-key",
    );
    let client = HttpProviderClient::new(
        OpenAiCompatibleAdapter::new(cfg).unwrap(),
        Duration::from_secs(30),
    )
    .unwrap();
    let mut runtime = Runtime::new();

    let start = Instant::now();
    let res = runtime
        .run_agent_loop(
            &client,
            "Inspect repository status and locate target symbols.",
            OperatingMode::Auto,
            repo,
            1,
            AgentLoopConfig::default(),
        )
        .await
        .expect("e2e chat loop");
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    server.abort();
    assert_eq!(res.turns, 3, "expected 3 turns, got {}", res.turns);
    elapsed_ms
}

async fn run_e2e_multiturn_anthropic(repo: &Path, chunk_delay: Duration) -> f64 {
    let t1 = anthropic_tool_call_sse(&[
        ("a1", "shell", r#"{"command":"git status --porcelain"}"#),
        ("a2", "shell", r#"{"command":"git log -n 5 --oneline"}"#),
        ("a3", "search", r#"{"query":"target_symbol_alpha"}"#),
        ("a4", "read", r#"{"path":"src/pkg_06/mod_0042.rs","start_line":1,"limit":40}"#),
    ]);
    let t2 = anthropic_tool_call_sse(&[
        ("a5", "search", r#"{"query":"NonExistentVariantCase999"}"#),
        ("a6", "shell", r#"{"command":"wc -l src/pkg_06/mod_0042.rs"}"#),
        ("a7", "search", r#"{"patterns":["target_symbol_beta","target_symbol_gamma"]}"#),
    ]);
    let t3 = vec![
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_3\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":200,\"output_tokens\":1}}}\n\n".to_string(),
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n".to_string(),
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"All checks complete.\"}}\n\n".to_string(),
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n".to_string(),
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\n".to_string(),
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string(),
    ];

    let (base_url, server) = spawn_mock_sse_server(vec![t1, t2, t3], chunk_delay).await;
    let cfg = ProviderConfig::anthropic(
        format!("{base_url}/v1/messages"),
        "claude-sonnet-4-5",
        "bench-key",
    );
    let client = HttpProviderClient::new(
        AnthropicAdapter::new(cfg).unwrap(),
        Duration::from_secs(30),
    )
    .unwrap();
    let mut runtime = Runtime::new();

    let start = Instant::now();
    let res = runtime
        .run_agent_loop(
            &client,
            "Inspect repository status and locate target symbols.",
            OperatingMode::Auto,
            repo,
            1,
            AgentLoopConfig::default(),
        )
        .await
        .expect("e2e anthropic loop");
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    server.abort();
    assert_eq!(res.turns, 3, "expected 3 turns, got {}", res.turns);
    elapsed_ms
}

fn main() {
    let repo: PathBuf = std::env::temp_dir().join(format!(
        "slim-universal-speed-bench-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&repo);
    create_synthetic_repo(&repo, 1_200, true);

    let mut all = Vec::new();
    all.extend(bench_cold_index_and_tools(&repo));
    all.extend(bench_sse_hot_parsers());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let mut chat_fast = Vec::new();
    let mut chat_stream = Vec::new();
    let mut anth_fast = Vec::new();
    let mut anth_stream = Vec::new();
    for _ in 0..3 {
        chat_fast.push(rt.block_on(run_e2e_multiturn_chat(&repo, Duration::ZERO)));
        anth_fast.push(rt.block_on(run_e2e_multiturn_anthropic(&repo, Duration::ZERO)));
        chat_stream.push(rt.block_on(run_e2e_multiturn_chat(&repo, Duration::from_millis(8))));
        anth_stream.push(rt.block_on(run_e2e_multiturn_anthropic(&repo, Duration::from_millis(8))));
    }
    all.push(("e2e_3turn_chat_fast_ms", median_ms(chat_fast)));
    all.push(("e2e_3turn_anthropic_fast_ms", median_ms(anth_fast)));
    all.push(("e2e_3turn_chat_stream_8ms_ms", median_ms(chat_stream)));
    all.push(("e2e_3turn_anthropic_stream_8ms_ms", median_ms(anth_stream)));

    println!("=== SLIM UNIVERSAL SPEED BENCHMARK ===");
    for (name, val) in &all {
        println!("{name}={val:.3}");
    }

    let _ = fs::remove_dir_all(&repo);
}
