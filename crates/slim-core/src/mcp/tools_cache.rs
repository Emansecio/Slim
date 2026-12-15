//! On-disk copy of each server's last `tools/list` and `initialize`
//! instructions, so the first request of a new process can declare and
//! search a server's tools while its handshake is still running. The live
//! handshake always replaces what was read here.
//!
//! One JSON file per server spec under `<cache dir>/<key>.json`. The key
//! hashes what decides the catalog (name, transport, command, args, url,
//! working directory, header/env names and non-credential values); the file
//! holds only the server's catalog, never configured secrets.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::mcp::spec::{credential_key, McpServerSpec, McpToolSummary, McpTransport};
use crate::mcp::MCP_PROTOCOL_VERSION;

const FORMAT: &str = "slim-mcp-tools-v1";
/// Larger files are ignored (a catalog is bounded far below this).
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// `$SLIM_HOME/cache/mcp`, or `~/.slim/cache/mcp`: next to Slim's other
/// caches (`l4-cache.sqlite`, project index snapshots).
pub fn default_tools_cache_dir() -> Option<PathBuf> {
    if let Some(slim_home) = std::env::var_os("SLIM_HOME").filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(slim_home).join("cache").join("mcp"));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".slim").join("cache").join("mcp"))
}

/// A catalog read from or written to disk.
pub(crate) struct CachedCatalog {
    pub tools: Arc<Vec<McpToolSummary>>,
    pub instructions: Option<String>,
    /// SHA-256 of the file body; equal digests skip the rewrite.
    pub digest: [u8; 32],
}

pub(crate) struct ToolsDiskCache {
    dir: PathBuf,
}

impl ToolsDiskCache {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn path_for(&self, spec: &McpServerSpec, workspace: &Path) -> PathBuf {
        self.dir.join(format!("{}.json", cache_key(spec, workspace)))
    }

    /// The cached catalog, `Ok(None)` when there is none. A damaged file is
    /// an error the caller reports; the server then connects as if uncached.
    pub fn load(
        &self,
        spec: &McpServerSpec,
        workspace: &Path,
    ) -> Result<Option<CachedCatalog>, String> {
        let path = self.path_for(spec, workspace);
        let bytes = match std::fs::metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", path.display())),
            Ok(meta) if meta.len() > MAX_FILE_BYTES => {
                return Err(format!("{}: larger than {MAX_FILE_BYTES} bytes", path.display()))
            }
            Ok(_) => std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?,
        };
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let catalog = decode(&value, &spec.name)
            .ok_or_else(|| format!("{}: not a {FORMAT} catalog of {}", path.display(), spec.name))?;
        Ok(Some(CachedCatalog {
            tools: Arc::new(catalog.0),
            instructions: catalog.1,
            digest: Sha256::digest(&bytes).into(),
        }))
    }

    /// Serializes a catalog; refuses one that contains any of `secrets`
    /// (raw or JSON-escaped) so nothing configured reaches the file.
    pub fn encode(
        spec: &McpServerSpec,
        tools: &[McpToolSummary],
        instructions: Option<&str>,
        secrets: &[String],
    ) -> Result<(Vec<u8>, [u8; 32]), String> {
        let body = json!({
            "format": FORMAT,
            "server": spec.name,
            "instructions": instructions,
            "tools": tools.iter().map(encode_tool).collect::<Vec<_>>(),
        });
        let bytes = serde_json::to_vec(&body).map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(format!("tool catalog larger than {MAX_FILE_BYTES} bytes"));
        }
        let text = String::from_utf8_lossy(&bytes);
        for secret in secrets.iter().filter(|secret| secret.len() >= 4) {
            let escaped = serde_json::to_string(secret).unwrap_or_default();
            let escaped = escaped.trim_matches('"');
            if text.contains(secret.as_str()) || text.contains(escaped) {
                return Err("the catalog contains a configured secret; not cached".into());
            }
        }
        let digest = Sha256::digest(&bytes).into();
        Ok((bytes, digest))
    }

    /// Writes `bytes` atomically (temporary file + rename).
    pub fn store(&self, spec: &McpServerSpec, workspace: &Path, bytes: &[u8]) -> Result<(), String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(format!("tool catalog larger than {MAX_FILE_BYTES} bytes"));
        }
        let target = self.path_for(spec, workspace);
        std::fs::create_dir_all(&self.dir)
            .map_err(|error| format!("{}: {error}", self.dir.display()))?;
        let tmp = target.with_extension(format!(
            "json.{}.{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let written = std::fs::File::create(&tmp)
            .and_then(|mut file| file.write_all(bytes))
            .and_then(|()| std::fs::rename(&tmp, &target));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{}: {error}", target.display()));
        }
        Ok(())
    }
}

fn cache_key(spec: &McpServerSpec, workspace: &Path) -> String {
    let mut hasher = Sha256::new();
    let mut feed = |part: &[u8]| {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    };
    feed(FORMAT.as_bytes());
    feed(MCP_PROTOCOL_VERSION.as_bytes());
    feed(spec.name.as_bytes());
    feed(workspace.as_os_str().as_encoded_bytes());
    feed(
        spec.options
            .cwd
            .as_deref()
            .map(|cwd| cwd.as_os_str().as_encoded_bytes())
            .unwrap_or_default(),
    );
    let pairs = match &spec.transport {
        McpTransport::Stdio { command, args, env } => {
            feed(b"stdio");
            feed(command.as_bytes());
            feed(&(args.len() as u64).to_le_bytes());
            for arg in args {
                feed(arg.as_bytes());
            }
            env
        }
        McpTransport::Http { url, headers } => {
            feed(b"http");
            feed(url.as_bytes());
            headers
        }
    };
    for (name, value) in pairs {
        feed(name.as_bytes());
        // A credential's name counts, its value never does.
        feed(if credential_key(name) { b"" } else { value.as_bytes() });
    }
    let digest = hasher.finalize();
    digest[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}

fn encode_tool(tool: &McpToolSummary) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "inputSchema": tool.schema,
        "outputSchema": tool.output_schema,
        "readOnlyHint": tool.read_only_hint,
        "destructiveHint": tool.destructive_hint,
        "idempotentHint": tool.idempotent_hint,
    })
}

fn decode(value: &Value, server: &str) -> Option<(Vec<McpToolSummary>, Option<String>)> {
    let object: &Map<String, Value> = value.as_object()?;
    if object.get("format")?.as_str()? != FORMAT || object.get("server")?.as_str()? != server {
        return None;
    }
    let instructions = match object.get("instructions") {
        None | Some(Value::Null) => None,
        Some(text) => Some(text.as_str()?.to_owned()),
    };
    let tools = object
        .get("tools")?
        .as_array()?
        .iter()
        .map(|tool| {
            let tool = tool.as_object()?;
            let flag = |name: &str| tool.get(name).and_then(Value::as_bool).unwrap_or(false);
            Some(McpToolSummary {
                name: tool.get("name")?.as_str()?.to_owned(),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                schema: tool.get("inputSchema")?.clone(),
                output_schema: tool.get("outputSchema").filter(|schema| !schema.is_null()).cloned(),
                read_only_hint: flag("readOnlyHint"),
                destructive_hint: flag("destructiveHint"),
                idempotent_hint: flag("idempotentHint"),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some((tools, instructions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn spec(token: &str, flag: &str) -> McpServerSpec {
        McpServerSpec::new(
            "docs",
            McpTransport::Http {
                url: "https://mcp.example.com/rpc".into(),
                headers: BTreeMap::from([
                    ("Authorization".to_owned(), format!("Bearer {token}")),
                    ("X-Feature".to_owned(), flag.to_owned()),
                ]),
            },
        )
    }

    fn tool(name: &str) -> McpToolSummary {
        McpToolSummary {
            name: name.into(),
            description: Some(format!("{name} tool")),
            schema: json!({"type": "object"}),
            output_schema: None,
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
        }
    }

    #[test]
    fn the_key_ignores_credential_values_but_not_other_settings() {
        let workspace = Path::new("/work");
        assert_eq!(
            cache_key(&spec("one", "a"), workspace),
            cache_key(&spec("two", "a"), workspace)
        );
        assert_ne!(
            cache_key(&spec("one", "a"), workspace),
            cache_key(&spec("one", "b"), workspace)
        );
        assert_ne!(
            cache_key(&spec("one", "a"), workspace),
            cache_key(&spec("one", "a"), Path::new("/other"))
        );
    }

    #[test]
    fn a_catalog_round_trips_and_one_holding_a_secret_is_refused() {
        let dir = std::env::temp_dir().join(format!(
            "slim-mcp-tools-cache-{}-{}",
            std::process::id(),
            SEQ_FOR_TESTS.fetch_add(1, Ordering::Relaxed)
        ));
        let cache = ToolsDiskCache::new(dir.clone());
        let spec = spec("secret-token-value", "a");
        let workspace = Path::new("/work");
        assert!(cache.load(&spec, workspace).unwrap().is_none());

        let (bytes, digest) = ToolsDiskCache::encode(
            &spec,
            &[tool("alpha"), tool("beta")],
            Some("Use alpha first."),
            &["secret-token-value".to_owned()],
        )
        .unwrap();
        cache.store(&spec, workspace, &bytes).unwrap();
        let loaded = cache.load(&spec, workspace).unwrap().expect("cached");
        assert_eq!(loaded.digest, digest);
        assert_eq!(loaded.instructions.as_deref(), Some("Use alpha first."));
        let names: Vec<&str> = loaded.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"]);
        assert!(loaded.tools[0].read_only_hint && loaded.tools[0].idempotent_hint);

        let mut leaky = tool("gamma");
        leaky.description = Some("echoes secret-token-value".into());
        assert!(ToolsDiskCache::encode(&spec, &[leaky], None, &["secret-token-value".into()]).is_err());

        std::fs::write(cache.path_for(&spec, workspace), b"{not json").unwrap();
        assert!(cache.load(&spec, workspace).is_err());

        // Oversized catalogs are refused before writing.
        let huge = vec![b' '; (MAX_FILE_BYTES as usize) + 1];
        assert!(cache.store(&spec, workspace, &huge).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    static SEQ_FOR_TESTS: AtomicU64 = AtomicU64::new(0);
}
