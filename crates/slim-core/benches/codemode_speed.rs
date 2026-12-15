//! Code Mode speed & context-economy benchmark for Slim.
//!
//! Measures both wall-clock execution speed and exact HTTP wire bytes sent to
//! the provider across realistic Code Mode workloads:
//! 1. Static schema & prompt tax (minimal and full feature flags)
//! 2. Cold single-cell startup vs warm single-cell trivial JS
//! 3. TypeScript-annotated cell execution
//! 4. Sequential 10x `slim.read` calls vs Parallel `Promise.all` 12x `slim.read`
//! 5. `slim.readMany` (16 files, structured) + `slim.grepIndex` + `slim.outlineMany`
//! 6. Large structured payload transfer + sync helpers (`store`/`load`/`describeTool`)
//! 7. Realistic 10-turn Code Mode AgentLoop (with failures, retries, string returns,
//!    file mutations, and read-after-write) measuring BOTH latency and exact
//!    cumulative HTTP wire bytes sent across all turns.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slim_core::{
    AgentLoopConfig, HttpProviderClient, OpenAiCompatibleAdapter, OperatingMode, ProviderConfig,
    Runtime,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn median_ms(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn create_synthetic_repo(root: &Path, file_count: usize) {
    fs::create_dir_all(root.join("src")).expect("create src");
    for d in 0..8 {
        fs::create_dir_all(root.join(format!("src/mod_{d:02}"))).expect("create dir");
    }
    for i in 0..file_count {
        let dir = i % 8;
        let path = root.join(format!("src/mod_{dir:02}/file_{i:03}.rs"));
        let mut content = String::with_capacity(2048);
        content.push_str(&format!(
            "// Synthetic Rust module {i}\npub struct Service{i} {{\n    pub id: usize,\n    pub label: String,\n}}\n\nimpl Service{i} {{\n    pub fn compute(&self, input: usize) -> usize {{\n        let mut acc = input.wrapping_add(self.id);\n"
        ));
        for k in 0..24 {
            content.push_str(&format!(
                "        acc = acc.wrapping_mul({}).wrapping_add({}); // step {k} in module {i}\n",
                (k % 7) + 3,
                k * 11 + i
            ));
        }
        content.push_str("        acc\n    }\n}\n");
        if i == 10 {
            content.push_str("\npub fn alpha_entry(x: usize) -> usize { x + 42 }\n");
        }
        if i == 25 {
            content.push_str("\npub fn beta_entry(x: usize) -> usize { alpha_entry(x) * 2 }\n");
        }
        fs::write(path, content).expect("write synthetic file");
    }
}

fn chat_tool_call_sse(call_id: &str, code: &str) -> Vec<String> {
    let args = serde_json::to_string(&json!({ "code": code })).expect("serialize args");
    let first = json!({
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": { "name": "codemode", "arguments": args }
                }]
            }
        }]
    });
    vec![
        format!("data: {first}\n\n"),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":30}}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ]
}

fn chat_final_sse(text: &str) -> Vec<String> {
    let msg = json!({
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text }
        }]
    });
    vec![
        format!("data: {msg}\n\n"),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10}}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ]
}

struct CapturedRequests {
    bodies: Mutex<Vec<Vec<u8>>>,
}

async fn spawn_mock_sse_server(
    turns: Vec<Vec<String>>,
) -> (String, Arc<CapturedRequests>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let turns = Arc::new(turns);
    let idx = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(CapturedRequests {
        bodies: Mutex::new(Vec::new()),
    });
    let cap_clone = Arc::clone(&captured);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let turns = Arc::clone(&turns);
            let idx = Arc::clone(&idx);
            let cap = Arc::clone(&cap_clone);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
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
                            let body = buf[hend..hend + content_len].to_vec();
                            cap.bodies.lock().expect("bodies").push(body);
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
                    if stream.write_all(chunk.as_bytes()).await.is_err() {
                        return;
                    }
                }
                let _ = stream.flush().await;
            });
        }
    });
    (format!("http://{addr}"), captured, handle)
}

async fn run_single_cell_turn(repo: &Path, code: &str) -> (f64, usize) {
    let turns = vec![
        chat_tool_call_sse("call_1", code),
        chat_final_sse("done"),
    ];
    let (base_url, cap, server) = spawn_mock_sse_server(turns).await;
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
            "Run cell.",
            OperatingMode::Code,
            repo,
            1,
            AgentLoopConfig::default(),
        )
        .await;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    server.abort();
    assert!(res.is_ok(), "single cell failed: {res:?}");
    let tool_msg_bytes = {
        let bodies = cap.bodies.lock().unwrap();
        bodies
            .last()
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
            .and_then(|v| {
                v["messages"]
                    .as_array()?
                    .iter()
                    .rev()
                    .find(|m| m["role"] == "tool")
                    .and_then(|m| m["content"].as_str())
                    .map(str::len)
            })
            .unwrap_or(0)
    };
    (elapsed_ms, tool_msg_bytes)
}

async fn run_cell_loop_same_runtime(repo: &Path, codes: &[(&str, &str)]) -> (f64, Vec<usize>, usize) {
    let mut turns: Vec<Vec<String>> = codes
        .iter()
        .enumerate()
        .map(|(i, (_, code))| chat_tool_call_sse(&format!("c_{i}"), code))
        .collect();
    turns.push(chat_final_sse("All steps completed."));
    let (base_url, cap, server) = spawn_mock_sse_server(turns).await;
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
            "Investigate and update synthetic workspace.",
            OperatingMode::Code,
            repo,
            1,
            AgentLoopConfig::default(),
        )
        .await;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    server.abort();
    assert!(res.is_ok(), "multi-turn loop failed: {res:?}");

    let bodies = cap.bodies.lock().unwrap();
    let per_turn_bytes: Vec<usize> = bodies.iter().map(Vec::len).collect();
    let total_bytes: usize = per_turn_bytes.iter().sum();
    (elapsed_ms, per_turn_bytes, total_bytes)
}

fn measure_static_schemas() {
    let minimal = Runtime::advertised_tool_definitions_for_flags(
        OperatingMode::Code,
        false,
        false,
        false,
        false,
        false,
        false,
        false,
    );
    let typical = Runtime::advertised_tool_definitions_for_flags(
        OperatingMode::Code,
        true,
        true,
        true,
        true,
        true,
        true,
        true,
    );
    let min_bytes = serde_json::to_string(&*minimal).unwrap().len();
    let typ_bytes = serde_json::to_string(&*typical).unwrap().len();
    let codemode_only_typ = serde_json::to_string(&typical[0]).unwrap().len();
    println!("=== STATIC SCHEMA ECONOMY ===");
    println!("  Code Mode minimal tools JSON : {min_bytes} B (~{} tok)", min_bytes.div_ceil(4));
    println!("  Code Mode full tools JSON    : {typ_bytes} B (~{} tok) [codemode={codemode_only_typ} B, {} tools]", typ_bytes.div_ceil(4), typical.len());
}

fn main() {
    let tmp = std::env::temp_dir().join(format!("slim-codemode-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    create_synthetic_repo(&tmp, 64);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio rt");

    measure_static_schemas();

    rt.block_on(async {
        // Warm workspace index so filesystem noise is minimized for steady-state benches
        let _ = slim_core::project_index::for_workspace(&tmp);
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 1. Cold first cell
        let (cold_ms, _) = run_single_cell_turn(&tmp, "return 1 + 2;").await;
        println!("\n=== SPEED BENCHMARKS (release) ===");
        println!("  1. Cold first cell (return 1+2)             : {cold_ms:7.2} ms");

        // 2. Warm trivial cell (15 iterations inside 1 AgentLoop to isolate pure cell overhead)
        let trivial_codes: Vec<(&str, &str)> = (0..15).map(|_| ("trivial", "return 1 + 2;")).collect();
        let mut trivial_samples = Vec::new();
        for _ in 0..5 {
            let (ms, _, _) = run_cell_loop_same_runtime(&tmp, &trivial_codes).await;
            trivial_samples.push(ms / 15.0);
        }
        println!("  2. Warm trivial cell (avg/cell over 15)     : {:7.2} ms", median_ms(trivial_samples));

        // 3. TypeScript-annotated cell (15 cells)
        let ts_code = r#"
interface Entry { name: string; score: number; tags?: string[]; }
type Scored = { name: string; total: number };
const items: Entry[] = [
  { name: "alpha", score: 10, tags: ["a", "b"] },
  { name: "beta", score: 20 },
  { name: "gamma", score: 30, tags: ["c"] }
];
const compute = (e: Entry, weight: number = 2): Scored => ({
  name: e.name as string,
  total: e.score * weight + (e.tags?.length ?? 0)
});
return items.map((x: Entry) => compute(x, 3));
"#;
        let ts_codes: Vec<(&str, &str)> = (0..15).map(|_| ("ts", ts_code)).collect();
        let mut ts_samples = Vec::new();
        for _ in 0..5 {
            let (ms, _, _) = run_cell_loop_same_runtime(&tmp, &ts_codes).await;
            ts_samples.push(ms / 15.0);
        }
        println!("  3. TypeScript-annotated cell (avg/cell)     : {:7.2} ms", median_ms(ts_samples));

        // 4. Parallel Promise.all 12x slim.read (structured: true)
        let par12_code = r#"
const paths = Array.from({length: 12}, (_, i) => `src/mod_${String(i % 8).padStart(2, '0')}/file_${String(i).padStart(3, '0')}.rs`);
const res = await Promise.all(paths.map(path => slim.read({ path, structured: true })));
return res.map(r => ({ path: r.path, lines: r.total_lines, len: r.content.length }));
"#;
        let mut par12_samples = Vec::new();
        for _ in 0..7 {
            let (ms, _) = run_single_cell_turn(&tmp, par12_code).await;
            par12_samples.push(ms);
        }
        println!("  4. Parallel Promise.all 12x slim.read       : {:7.2} ms", median_ms(par12_samples));

        // 5. slim.readMany 16 files (structured: true)
        let readmany_code = r#"
const paths = Array.from({length: 16}, (_, i) => `src/mod_${String(i % 8).padStart(2, '0')}/file_${String(i).padStart(3, '0')}.rs`);
const map = await slim.readMany(paths, { structured: true });
return Object.entries(map).map(([k, v]) => ({ path: k, lines: v.total_lines }));
"#;
        let mut rm_samples = Vec::new();
        for _ in 0..7 {
            let (ms, _) = run_single_cell_turn(&tmp, readmany_code).await;
            rm_samples.push(ms);
        }
        println!("  5. slim.readMany 16 files (structured)      : {:7.2} ms", median_ms(rm_samples));

        // 6. Multi-query grepIndex + outlineMany + glob in parallel
        let inspect_code = r#"
const [g, o, f] = await Promise.all([
  slim.grepIndex(["alpha_entry", "beta_entry", "wrapping_mul"], { max_hits: 200 }),
  slim.outlineMany({ glob: "src/**/*.rs", limit: 24 }),
  slim.glob({ pattern: "src/**/*.rs" })
]);
return { hits: g.matches.length, outlined: Object.keys(o).length, files: f.files.length };
"#;
        let mut insp_samples = Vec::new();
        for _ in 0..7 {
            let (ms, _) = run_single_cell_turn(&tmp, inspect_code).await;
            insp_samples.push(ms);
        }
        println!("  6. Parallel grepIndex+outlineMany+glob      : {:7.2} ms", median_ms(insp_samples));

        // 7. Heavy JSON bridge transfer + store/load/describeTool burst
        let helper_code = r#"
const desc = describeTool('slim.read');
for (let i = 0; i < 12; i++) {
  store('k' + i, { i, data: 'x'.repeat(200) });
}
let loaded = 0;
for (let i = 0; i < 12; i++) {
  if (load('k' + i)?.i === i) loaded++;
}
return { desc, loaded };
"#;
        let mut helper_samples = Vec::new();
        let mut desc_payload_bytes = 0usize;
        for _ in 0..7 {
            let (ms, bytes) = run_single_cell_turn(&tmp, helper_code).await;
            helper_samples.push(ms);
            desc_payload_bytes = bytes;
        }
        println!("  7. 24x store/load + describeTool            : {:7.2} ms (result={desc_payload_bytes} B)", median_ms(helper_samples));

        // 8. String return payload economy (file content returned directly)
        let str_return_code = r#"
const content = await slim.read({ path: "src/mod_02/file_010.rs" });
return content;
"#;
        let (_, str_bytes) = run_single_cell_turn(&tmp, str_return_code).await;
        let raw_file_len = fs::read_to_string(tmp.join("src/mod_02/file_010.rs")).unwrap().len();
        println!("\n=== RETURN PAYLOAD ECONOMY ===");
        println!("  String return (file={raw_file_len} B)        : {str_bytes} B (overhead {:+.1}%)", ((str_bytes as f64 / raw_file_len as f64) - 1.0) * 100.0);
        println!("  describeTool('slim.read') result            : {desc_payload_bytes} B");

        // 9. Realistic 10-turn Code Mode AgentLoop (speed + cumulative wire bytes)
        let session_steps: Vec<(&str, &str)> = vec![
            ("explore1", r#"
// Discover workspace layout and locate alpha_entry / beta_entry
const [files, grep, outlines] = await Promise.all([
  slim.glob({ pattern: "src/**/*.rs" }),
  slim.grepIndex(["alpha_entry", "beta_entry"]),
  slim.outlineMany({ glob: "src/mod_02/*.rs", limit: 16 })
]);
return { fileCount: files.files.length, matches: grep.matches, outlines };
"#),
            ("read1", r#"
// Read target files in full to understand implementation details
const a = await slim.read({ path: "src/mod_02/file_010.rs" });
const b = await slim.read({ path: "src/mod_01/file_025.rs" });
return "=== file_010 ===\n" + a + "\n=== file_025 ===\n" + b;
"#),
            ("fail_syntax_or_runtime", r#"
// Intentional failed attempt (typical real-world retry) with medium JS body
const targets = [
  "src/mod_00/file_000.rs",
  "src/mod_01/file_001.rs",
  "src/mod_02/file_002.rs",
  "src/mod_03/file_003.rs",
  "src/mod_04/file_004.rs",
  "src/mod_05/file_005.rs"
];
const info = await slim.readMany(targets);
const missing = await slim.read({ path: "src/does_not_exist_yet.rs" });
return { count: Object.keys(info).length, missing };
"#),
            ("inspect_schema", r#"
// Inspect tool signatures and read more files in parallel
const sigs = [describeTool('slim.read'), describeTool('slim.patch'), describeTool('slim.search')];
const batch = await slim.readMany([
  "src/mod_00/file_000.rs",
  "src/mod_01/file_001.rs",
  "src/mod_02/file_002.rs"
]);
return { sigs, keys: Object.keys(batch) };
"#),
            ("read_more", r#"
// Read another slice of modules and return raw text summary
const files = await slim.readMany([
  "src/mod_03/file_003.rs",
  "src/mod_04/file_004.rs",
  "src/mod_05/file_005.rs"
]);
return Object.entries(files).map(([k, v]) => `## ${k}\n${v}`).join("\n");
"#),
            ("patch1", r#"
// Patch file_010.rs using slim.patch
const res = await slim.patch({
  path: "src/mod_02/file_010.rs",
  edits: [{
    expected: "pub fn alpha_entry(x: usize) -> usize { x + 42 }",
    replacement: "pub fn alpha_entry(x: usize) -> usize { x + 43 }"
  }]
});
return res;
"#),
            ("fail_patch2", r#"
// Failed patch attempt with large script body to measure failed-call elision
const candidates = [
  "src/mod_01/file_025.rs",
  "src/mod_02/file_010.rs"
];
const before = await slim.readMany(candidates);
await slim.patch({
  path: "src/mod_01/file_025.rs",
  edits: [{
    expected: "NON_EXISTENT_PATTERN_THAT_FAILS",
    replacement: "pub fn beta_entry(x: usize) -> usize { alpha_entry(x) * 3 }"
  }]
});
return { before: Object.keys(before) };
"#),
            ("patch2_fixed", r#"
// Fixed patch on file_025.rs
const res = await slim.patch({
  path: "src/mod_01/file_025.rs",
  edits: [{
    expected: "pub fn beta_entry(x: usize) -> usize { alpha_entry(x) * 2 }",
    replacement: "pub fn beta_entry(x: usize) -> usize { alpha_entry(x) * 3 }"
  }]
});
return res;
"#),
            ("verify1", r#"
// Re-read both modified files and grep for entries
const [files, grep] = await Promise.all([
  slim.readMany(["src/mod_02/file_010.rs", "src/mod_01/file_025.rs"]),
  slim.grepIndex(["alpha_entry", "beta_entry"])
]);
return { files, matches: grep.matches };
"#),
            ("cleanup", r#"
// Restore files for repeatable benchmark runs
await Promise.all([
  slim.patch({
    path: "src/mod_02/file_010.rs",
    edits: [{
      expected: "pub fn alpha_entry(x: usize) -> usize { x + 43 }",
      replacement: "pub fn alpha_entry(x: usize) -> usize { x + 42 }"
    }]
  }),
  slim.patch({
    path: "src/mod_01/file_025.rs",
    edits: [{
      expected: "pub fn beta_entry(x: usize) -> usize { alpha_entry(x) * 3 }",
      replacement: "pub fn beta_entry(x: usize) -> usize { alpha_entry(x) * 2 }"
    }]
  })
]);
return "restored";
"#),
        ];

        let mut e2e_ms_samples = Vec::new();
        let mut last_per_turn = Vec::new();
        let mut last_total = 0usize;
        for _ in 0..3 {
            let (ms, per_turn, total) = run_cell_loop_same_runtime(&tmp, &session_steps).await;
            e2e_ms_samples.push(ms);
            last_per_turn = per_turn;
            last_total = total;
        }
        println!("\n=== 10-TURN REALISTIC CODE MODE SESSION ===");
        println!("  Total E2E latency (median of 3)             : {:7.2} ms", median_ms(e2e_ms_samples));
        println!("  Turn 1 HTTP body                            : {} B (~{} tok)", last_per_turn.first().copied().unwrap_or(0), last_per_turn.first().copied().unwrap_or(0).div_ceil(4));
        println!("  Final turn HTTP body                        : {} B (~{} tok)", last_per_turn.last().copied().unwrap_or(0), last_per_turn.last().copied().unwrap_or(0).div_ceil(4));
        println!("  Cumulative HTTP wire bytes (11 requests)    : {} B (~{} tok)", last_total, last_total.div_ceil(4));
    });

    let _ = fs::remove_dir_all(&tmp);
}
