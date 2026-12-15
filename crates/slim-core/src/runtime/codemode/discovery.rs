//! Discovery helpers of codemode (`searchTools`, `describeTool`,
//! `listServers`). They read the same catalogs, ranking and hidden-tool
//! filter as the `mcp` gateway and never consume the tool budget. They are
//! synchronous for the program: the worker blocks until the host replies,
//! while calls already in flight keep running. In Code mode `describeTool`
//! also describes `slim.<tool>` and adds a TypeScript `signature`.

use super::*;
use crate::mcp::{McpCleanupStatus, McpInterruption};
use engine::SearchArgs;

/// `searchTools()` hits when the script gives no limit (Pi's default).
const DEFAULT_SEARCH_LIMIT: usize = 8;

impl Runtime {
    pub(super) async fn codemode_discovery(
        &mut self,
        command: Command,
        scope: &CellScope<'_>,
        cell: &engine::Cell,
    ) -> Result<Value, String> {
        if cell.cancellation.is_cancelled() {
            return Err("cell cancelled or deadline exceeded".into());
        }
        if let Command::DescribeTool { name } = &command {
            if let Some(native) = name
                .strip_prefix("slim.")
                .filter(|_| !scope.natives.is_empty())
            {
                return Ok(scope.native(native).map_or(Value::Null, |definition| {
                    (*describe_native_cached(name, native, definition)).clone()
                }));
            }
        }
        let Some(manager) = self.mcp.clone() else {
            return Err("no MCP servers configured".into());
        };
        let is_list_servers = matches!(command, Command::ListServers);
        // The cell's token is cancelled by the run and by the deadline.
        let cancellation = cell.cancellation.mcp_cancellation();
        let outcome = match command {
            Command::SearchTools(SearchArgs {
                query,
                limit,
                server,
            }) => {
                let limit = limit.unwrap_or(DEFAULT_SEARCH_LIMIT);
                if limit == 0 {
                    return Err("searchTools() limit must be a positive integer".into());
                }
                manager
                    .search_tools_value(server.as_deref(), &query, limit, cancellation)
                    .await
            }
            Command::DescribeTool { name } => {
                manager.describe_tool_value(&name, cancellation).await
            }
            _ => McpRequestOutcome::Completed(Ok(manager.list_servers_value())),
        };
        let mut value = match outcome {
            McpRequestOutcome::Completed(Ok(value)) => value,
            McpRequestOutcome::Completed(Err(error)) => return Err(error.to_string()),
            McpRequestOutcome::InterruptedBeforeSend {
                interruption,
                cleanup,
            }
            | McpRequestOutcome::OutcomeUncertain {
                interruption,
                cleanup,
            } => return Err(interrupted(interruption, cleanup)),
        };
        if !scope.natives.is_empty() {
            add_signature(&mut value);
        }
        if is_list_servers {
            cap_server_instructions(&mut value);
        } else if let Some(schema) = value.get_mut("inputSchema") {
            strip_schema_prose(schema);
        }
        redact_value(&mut value, &self.sensitive_values.0);
        if value.to_string().len() > MAX_JSON_BYTES {
            return Err("discovery result exceeds the 1 MiB bridge limit; narrow the query".into());
        }
        Ok(value)
    }
}

/// Strips redundant nested prose (`description`, `examples`, `$schema`, `title`)
/// from `inputSchema` while keeping all structural JSON Schema keys (`type`,
/// `properties`, `required`, `enum`, `items`, bounds) intact.
fn strip_schema_prose(schema: &mut Value) {
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("description");
        obj.remove("examples");
        obj.remove("$schema");
        obj.remove("title");
        for (_, v) in obj.iter_mut() {
            strip_schema_prose(v);
        }
    } else if let Some(arr) = schema.as_array_mut() {
        for item in arr.iter_mut() {
            strip_schema_prose(item);
        }
    }
}

fn cap_server_instructions(value: &mut Value) {
    const MAX_INSTRUCTIONS_CHARS: usize = 256;
    let Some(servers) = value.as_array_mut() else {
        return;
    };
    for server in servers {
        if let Some(obj) = server.as_object_mut() {
            if let Some(Value::String(instr)) = obj.get_mut("instructions") {
                if instr.chars().count() > MAX_INSTRUCTIONS_CHARS {
                    let mut cut: String = instr.chars().take(MAX_INSTRUCTIONS_CHARS - 1).collect();
                    cut.truncate(cut.trim_end().len());
                    cut.push('…');
                    *instr = cut;
                }
            }
        }
    }
}

/// `describeTool('slim.<tool>')`: the native definition in the shape of an
/// MCP description, with the signature of `slim.<tool>` as declared. Natives
/// resolve to their text output. Memoized across cells as `Arc<Value>` so the
/// JS worker can serve `describeTool('slim.*')` directly with zero IPC or clone.
pub(super) fn describe_native_cached(name: &str, native: &str, definition: &Value) -> Arc<Value> {
    static CACHE: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, Arc<Value>>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = CACHE.lock() {
        if let Some(cached) = guard.get(name) {
            return Arc::clone(cached);
        }
    }
    let description = definition["description"].as_str();
    let mut schema = definition["input_schema"].clone();
    let returns = definition
        .get("return_type")
        .and_then(Value::as_str)
        .unwrap_or("string");
    let sig = typescript::signature(native, description, &schema, returns);
    strip_schema_prose(&mut schema);
    let built = Arc::new(json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
        "signature": sig,
    }));
    if let Ok(mut guard) = CACHE.lock() {
        guard.insert(name.to_owned(), Arc::clone(&built));
    }
    built
}

/// Worker-local zero-IPC lookup for `describeTool('slim.<tool>')` using the
/// active cell's native allowlist. Returns `None` if `name` is not a `slim.*`
/// tool or the cell has no natives (Auto mode), so MCP handles it normally.
pub(super) fn describe_native_for_worker(
    name: &str,
    active_natives: &[&'static str],
) -> Option<Option<Arc<Value>>> {
    if active_natives.is_empty() {
        return None;
    }
    let native = name.strip_prefix("slim.")?;
    if !active_natives.contains(&native) {
        return Some(None);
    }
    let has_code_intel = active_natives.contains(&"code_intel");
    let has_subagents = active_natives.contains(&"subagent");
    let defs = super::native_definitions_for(has_code_intel, has_subagents);
    let def = defs
        .iter()
        .find(|d| d.get("name").and_then(Value::as_str) == Some(native));
    Some(def.map(|definition| describe_native_cached(name, native, definition)))
}

/// Adds the TypeScript signature to a described MCP tool. The call resolves
/// to `structuredContent`, typed by `outputSchema`, when the tool has one.
fn add_signature(described: &mut Value) {
    let Some(name) = described["name"].as_str() else {
        return;
    };
    let returns = described
        .get("outputSchema")
        .map_or_else(|| "unknown".to_owned(), typescript::ts_type);
    described["signature"] = Value::String(typescript::signature(
        name,
        described["description"].as_str(),
        &described["inputSchema"],
        &returns,
    ));
}

fn interrupted(interruption: McpInterruption, cleanup: McpCleanupStatus) -> String {
    format!("MCP discovery interrupted: {interruption:?}; cleanup: {cleanup:?}")
}
