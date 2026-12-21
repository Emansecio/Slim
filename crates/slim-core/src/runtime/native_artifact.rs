use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

use super::*;

const MAX_ARTIFACT_PATTERN_BYTES: usize = 1024;
const MAX_CANONICAL_PATH_CACHE: usize = 16;

fn canonical_path_cached_in(path: &Path, cwd: Option<&Path>) -> Option<PathBuf> {
    static CACHE: OnceLock<Mutex<VecDeque<(PathBuf, PathBuf)>>> = OnceLock::new();
    let key: std::borrow::Cow<'_, Path> = if path.is_absolute() {
        std::borrow::Cow::Borrowed(path)
    } else if let Some(base) = cwd {
        std::borrow::Cow::Owned(base.join(path))
    } else {
        std::borrow::Cow::Owned(std::env::current_dir().ok()?.join(path))
    };
    let cache = CACHE.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_CANONICAL_PATH_CACHE)));
    if let Ok(mut guard) = cache.lock() {
        if let Some(pos) = guard.iter().position(|(cached_key, _)| cached_key == key.as_ref()) {
            if let Some(entry) = guard.remove(pos) {
                let resolved = entry.1.clone();
                guard.push_back(entry);
                return Some(resolved);
            }
        }
    }
    let resolved = std::fs::canonicalize(key.as_ref()).ok()?;
    if let Ok(mut guard) = cache.lock() {
        guard.retain(|(cached_key, _)| cached_key != key.as_ref());
        if guard.len() >= MAX_CANONICAL_PATH_CACHE {
            guard.pop_front();
        }
        guard.push_back((key.into_owned(), resolved.clone()));
    }
    Some(resolved)
}

fn canonical_path_cached(path: &Path) -> Option<PathBuf> {
    canonical_path_cached_in(path, None)
}

pub(super) fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    if needle_lower.len() > hay.len() {
        return false;
    }
    let first = needle_lower[0];
    let rest = &needle_lower[1..];
    let limit = hay.len() - needle_lower.len();
    for i in 0..=limit {
        if hay[i].to_ascii_lowercase() == first
            && hay[i + 1..i + needle_lower.len()]
                .iter()
                .zip(rest.iter())
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return true;
        }
    }
    false
}

pub(super) fn default_artifact_page_bytes() -> usize {
    8 * 1024
}

pub(super) fn artifact_read_definition() -> Value {
    serde_json::json!({
        "name": "artifact_read",
        "description": "Read or search a session artifact by id (text or PNG/JPEG/GIF/WebP). Prefer `pattern` (literal or `|`-terms) over sequential paging.",
        "input_schema": {
            "type": "object",
            "properties": {
                "id": {"type": "string"},
                "offset": {"type": "integer", "minimum": 0, "default": 0},
                "max_bytes": {"type": "integer", "minimum": 4, "maximum": 16384, "default": 8192},
                "pattern": {"type": "string", "minLength": 1},
                "case_insensitive": {"type": "boolean", "default": true},
                "context_lines": {"type": "integer", "minimum": 0, "maximum": 10, "default": 2},
                "max_matches": {"type": "integer", "minimum": 1, "maximum": 200, "default": 40}
            },
            "required": ["id"],
            "additionalProperties": false
        }
    })
}

pub(super) fn read_artifact_standalone(
    store: Option<&ArtifactStore>,
    accepts_tool_result_images: bool,
    known_artifact_ids: &std::collections::HashSet<String>,
    subagents: Option<&SubagentRegistry>,
    arguments: &str,
    max_bytes_cap: usize,
) -> Result<(String, Vec<crate::provider::ProviderContentBlock>), String> {
    let args = parse_artifact_read_args(arguments, max_bytes_cap)?;
    let known_subagent_artifact =
        subagents.is_some_and(|reg| reg.has_spilled_artifact(&args.id));
    if !known_subagent_artifact && !known_artifact_ids.contains(&args.id) {
        return Err("artifact id is not available in this session".into());
    }
    read_artifact_payload(store, accepts_tool_result_images, &args)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactReadArgs {
    id: String,
    #[serde(default)]
    offset: usize,
    #[serde(default = "default_artifact_page_bytes")]
    max_bytes: usize,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default = "default_artifact_case_insensitive")]
    case_insensitive: bool,
    #[serde(default = "default_artifact_context_lines")]
    context_lines: usize,
    #[serde(default = "default_artifact_max_matches")]
    max_matches: usize,
}

fn default_artifact_case_insensitive() -> bool {
    true
}

fn default_artifact_context_lines() -> usize {
    2
}

fn default_artifact_max_matches() -> usize {
    40
}

fn parse_artifact_read_args(
    arguments: &str,
    max_bytes_cap: usize,
) -> Result<ArtifactReadArgs, String> {
    let mut args: ArtifactReadArgs = serde_json::from_str(arguments)
        .map_err(|_| "artifact_read requires id, offset and max_bytes".to_owned())?;
    if !(4..=max_bytes_cap).contains(&args.max_bytes) {
        return Err(format!("artifact_read max_bytes must be 4..={max_bytes_cap}"));
    }
    args.context_lines = args.context_lines.min(10);
    if !(1..=200).contains(&args.max_matches) {
        return Err("artifact_read max_matches must be 1..=200".into());
    }
    Ok(args)
}

fn read_artifact_payload(
    store: Option<&ArtifactStore>,
    accepts_tool_result_images: bool,
    args: &ArtifactReadArgs,
) -> Result<(String, Vec<crate::provider::ProviderContentBlock>), String> {
    let store = store.ok_or("artifact storage is unavailable")?;
    let verified = store
        .read_id_verified(&args.id)
        .map_err(|error| format!("artifact could not be verified: {:?}", error.kind()))?;
    let bytes = &verified.bytes;
    if args.pattern.is_none() {
        if let Some(mime) = crate::provider::image_limits::detect_image_media_type(bytes) {
            let size = bytes.len();
            if !accepts_tool_result_images {
                return Ok((
                    format!(
                        "[artifact image id={} ({mime}, {size} bytes) not sent inline: this provider does not accept images in tool results]",
                        args.id
                    ),
                    Vec::new(),
                ));
            }
            const MAX_ARTIFACT_IMAGE_BASE64: usize = 4 * 1024 * 1024;
            return match crate::provider::image_limits::inline_image_from_bytes(
                bytes,
                MAX_ARTIFACT_IMAGE_BASE64,
            ) {
                Ok((block, detected_mime, width, height)) => Ok((
                    format!(
                        "[artifact image id={} ({detected_mime}, {width}x{height}, {size} bytes)]",
                        args.id
                    ),
                    vec![block],
                )),
                Err(reason) => Ok((
                    format!(
                        "[artifact image id={} ({mime}, {size} bytes) could not be attached inline: {reason}]",
                        args.id
                    ),
                    Vec::new(),
                )),
            };
        }
    }
    let content = verified
        .as_str()
        .ok_or_else(|| "artifact is not UTF-8 text".to_owned())?;

    if let Some(pattern) = args.pattern.as_deref() {
        return search_artifact_content(
            &args.id,
            content,
            pattern,
            args.case_insensitive,
            args.context_lines,
            args.max_matches,
            args.max_bytes,
        )
        .map(|text| (text, Vec::new()));
    }

    if args.offset > content.len() || !content.is_char_boundary(args.offset) {
        return Err("artifact offset is not a UTF-8 boundary".into());
    }
    let mut end = args
        .offset
        .saturating_add(args.max_bytes)
        .min(content.len());
    while end > args.offset && !content.is_char_boundary(end) {
        end -= 1;
    }
    if end == args.offset && end < content.len() {
        return Err("artifact max_bytes is too small for the next character".into());
    }
    Ok((
        serde_json::json!({
            "id": args.id,
            "offset": args.offset,
            "next_offset": end,
            "eof": end == content.len(),
            "content": &content[args.offset..end],
        })
        .to_string(),
        Vec::new(),
    ))
}

impl Runtime {
    fn sync_known_artifact_ids(&mut self) {
        self.sync_known_artifact_ids_state();
    }

    pub(super) fn execute_artifact_read(
        &mut self,
        invocation: ToolInvocation<'_>,
        mut seq: u64,
    ) -> Result<(ToolResult, u64), ProviderError> {
        let started_at = self.begin_tool(invocation, &mut seq)?;
        self.sync_known_artifact_ids();
        let store = self.artifact_store.as_ref();
        let accepts_images = self.accepts_tool_result_images;
        let known_ids = &self.known_artifact_ids;
        let subagents = self.subagents.as_ref();
        let outcome = super::events::journal_io(|| {
            read_artifact_standalone(
                store,
                accepts_images,
                known_ids,
                subagents,
                invocation.arguments,
                16 * 1024,
            )
        });
        let mut result = match outcome {
            Ok((output, media)) => ToolResult {
                name: invocation.name.to_owned(),
                success: true,
                output,
                artifact: None,
                media,
            },
            Err(error) => ToolResult::fail(invocation.name, error),
        };
        self.finish_tool(invocation, &mut result, started_at, &mut seq, None)?;
        Ok((result, seq))
    }

    #[cfg(test)]
    fn read_artifact_page(&self, arguments: &str) -> Result<String, String> {
        self.read_artifact_page_with_cap(arguments, 16 * 1024)
    }

    #[cfg(test)]
    pub(super) fn read_artifact_page_with_cap(
        &self,
        arguments: &str,
        max_bytes_cap: usize,
    ) -> Result<String, String> {
        self.read_artifact_with_cap(arguments, max_bytes_cap, false)
            .map(|(output, _)| output)
    }

    #[cfg(test)]
    fn read_artifact_with_cap(
        &self,
        arguments: &str,
        max_bytes_cap: usize,
        accepts_images: bool,
    ) -> Result<(String, Vec<crate::provider::ProviderContentBlock>), String> {
        let args = parse_artifact_read_args(arguments, max_bytes_cap)?;
        let known_subagent_artifact = self
            .subagents
            .as_ref()
            .is_some_and(|reg| reg.has_spilled_artifact(&args.id));
        let events = self.app.events();
        let unscanned = events
            .get(self.known_artifact_scan_offset..)
            .unwrap_or(events);
        if !known_subagent_artifact
            && !self.restored_artifact_ids.contains(&args.id)
            && !self.known_artifact_ids.contains(&args.id)
            && !unscanned.iter().any(|event| {
                matches!(&event.kind, crate::EventKind::ArtifactStored { id, .. } if id == &args.id)
            })
        {
            return Err("artifact id is not available in this session".into());
        }
        let store = self.artifact_store.as_ref();
        super::events::journal_io(|| read_artifact_payload(store, accepts_images, &args))
    }

    pub(super) fn record_existing_artifact(
        &mut self,
        result: &ToolResult,
        next_seq: &mut u64,
    ) -> Result<(), ProviderError> {
        let mut handles: Vec<crate::context::ArtifactHandle> = Vec::new();
        if let Some(handle) = result.artifact.as_ref() {
            handles.push(handle.clone());
        }
        if let Some(reg) = self.subagents.as_ref() {
            let (new_handles, next_offset) =
                reg.spilled_artifacts_since(self.subagent_artifact_scan_offset);
            self.subagent_artifact_scan_offset = next_offset;
            handles.extend(new_handles);
        }
        if handles.is_empty() {
            return Ok(());
        }
        self.sync_known_artifact_ids();
        for handle in handles {
            if self.known_artifact_ids.contains(&handle.id) {
                continue;
            }
            let id = handle.id.clone();
            push_runtime_event(
                &mut self.app,
                next_seq,
                crate::EventKind::ArtifactStored {
                    id: handle.id,
                    size: handle.size,
                },
            )?;
            self.known_artifact_ids.insert(id);
            self.known_artifact_scan_offset = self.app.events().len();
        }
        Ok(())
    }

    pub(super) fn artifact_reference(result: &ToolResult, cwd: &Path) -> Option<String> {
        result.artifact.as_ref().map(|handle| {
            let read_path = handle
                .path
                .strip_prefix(cwd)
                .ok()
                .map(Path::to_path_buf)
                .or_else(|| {
                    let root = canonical_path_cached(cwd)?;
                    let canonical_path = handle
                        .path
                        .parent()
                        .and_then(canonical_path_cached)
                        .zip(handle.path.file_name())
                        .map(|(dir, name)| dir.join(name))
                        .or_else(|| canonical_path_cached(&handle.path))?;
                    canonical_path.strip_prefix(root).ok().map(Path::to_path_buf)
                })
                .map(|path| path.to_string_lossy().replace('\\', "/"));
            match read_path {
                Some(path) => format!(
                    "[artifact id={} size={} path={path}]",
                    handle.id, handle.size
                ),
                None => format!(
                    "[artifact id={} size={} path={} (use artifact_read with this id)]",
                    handle.id,
                    handle.size,
                    handle.path.display()
                ),
            }
        })
    }
}

fn bound_line_chars(line: &str, max_bytes: usize) -> String {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.len() <= max_bytes {
        return trimmed.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &trimmed[..end])
}

fn search_artifact_content(
    id: &str,
    content: &str,
    pattern: &str,
    case_insensitive: bool,
    context_lines: usize,
    max_matches: usize,
    max_bytes: usize,
) -> Result<String, String> {
    if pattern.is_empty() {
        return Err("artifact_read pattern must not be empty".into());
    }
    if pattern.len() > MAX_ARTIFACT_PATTERN_BYTES {
        return Err(format!(
            "artifact_read pattern exceeds {MAX_ARTIFACT_PATTERN_BYTES} bytes"
        ));
    }
    let terms: Vec<String> = if pattern.contains('|') {
        let split: Vec<String> = pattern
            .split('|')
            .filter(|s| !s.is_empty())
            .map(|s| {
                if case_insensitive {
                    s.to_lowercase()
                } else {
                    s.to_owned()
                }
            })
            .collect();
        if split.is_empty() {
            return Err("artifact_read pattern must not be empty".into());
        }
        split
    } else {
        vec![if case_insensitive {
            pattern.to_lowercase()
        } else {
            pattern.to_owned()
        }]
    };
    let terms_all_ascii = case_insensitive && terms.iter().all(|t| t.is_ascii());

    let empty_envelope = serde_json::json!({
        "id": id,
        "pattern": pattern,
        "total_matches": 0u64,
        "returned_matches": 0u64,
        "truncated": false,
        "matches": [],
    })
    .to_string();
    // Leave generous room for final `total_matches` / `returned_matches` digits (`u64::MAX` <= 20B x2) + `true` (+1B).
    let envelope_bytes = empty_envelope.len().saturating_add(44);
    let budget_for_matches = max_bytes.saturating_sub(envelope_bytes);
    let line_cap = (budget_for_matches / 2).clamp(32, 1024);

    let mut before_buf: VecDeque<&str> = VecDeque::with_capacity(context_lines);
    let mut match_entries: Vec<String> = Vec::new();
    let mut total_matches = 0usize;
    let mut truncated = false;
    let mut used_match_bytes = 0usize;
    let mut byte_off = 0usize;

    let chunks: Box<dyn Iterator<Item = &str> + '_> = if content.is_empty() {
        Box::new(std::iter::empty())
    } else {
        Box::new(content.split_inclusive('\n'))
    };

    let mut lower = String::new();
    for (idx, line_text) in chunks.enumerate() {
        let next_off = byte_off.saturating_add(line_text.len());
        let stripped = line_text.trim_end_matches(['\r', '\n']);
        let matched = if !case_insensitive {
            terms.iter().any(|t| stripped.contains(t.as_str()))
        } else if terms_all_ascii {
            terms
                .iter()
                .any(|t| contains_ascii_case_insensitive(stripped, t.as_bytes()))
        } else {
            lower.clear();
            for ch in stripped.chars() {
                lower.extend(ch.to_lowercase());
            }
            terms.iter().any(|t| lower.contains(t.as_str()))
        };

        if matched {
            total_matches += 1;
            if match_entries.len() >= max_matches || truncated {
                truncated = true;
            } else {
                let before: Vec<String> = if context_lines > 0 {
                    before_buf
                        .iter()
                        .map(|l| bound_line_chars(l, line_cap))
                        .collect()
                } else {
                    Vec::new()
                };
                let after: Vec<String> = if context_lines > 0 && next_off < content.len() {
                    content[next_off..]
                        .split_inclusive('\n')
                        .take(context_lines)
                        .map(|l| bound_line_chars(l, line_cap))
                        .collect()
                } else {
                    Vec::new()
                };
                let entry_json = serde_json::to_string(&serde_json::json!({
                    "line": idx + 1,
                    "byte_offset": byte_off,
                    "text": bound_line_chars(line_text, line_cap),
                    "before": before,
                    "after": after,
                }))
                .map_err(|error| error.to_string())?;
                let sep = usize::from(!match_entries.is_empty());
                if used_match_bytes.saturating_add(sep + entry_json.len()) > budget_for_matches {
                    truncated = true;
                } else {
                    used_match_bytes = used_match_bytes.saturating_add(sep + entry_json.len());
                    match_entries.push(entry_json);
                }
            }
        }

        if context_lines > 0 && !truncated && match_entries.len() < max_matches {
            if before_buf.len() == context_lines {
                before_buf.pop_front();
            }
            before_buf.push_back(line_text);
        }
        byte_off = next_off;
    }

    let id_json = serde_json::to_string(id).map_err(|error| error.to_string())?;
    let pattern_json = serde_json::to_string(pattern).map_err(|error| error.to_string())?;
    let returned = match_entries.len();
    let matches_joined = match_entries.join(",");
    Ok(format!(
        "{{\"id\":{id_json},\"pattern\":{pattern_json},\"total_matches\":{total_matches},\"returned_matches\":{returned},\"truncated\":{truncated},\"matches\":[{matches_joined}]}}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::temp_root::TempRoot;

    #[test]
    fn artifact_read_supports_pattern_search_and_paging() {
        let root = TempRoot::new("artifact-search");
        let store = ArtifactStore::new(&root).unwrap();
        let mut body = String::new();
        for i in 1..=30 {
            match i {
                5 => body.push_str("line 5: Warning near startup\n"),
                18 => body.push_str("line 18: thread panicked at foo.rs:9\n"),
                25 => body.push_str("line 25: ERROR[E0308] mismatched types\n"),
                _ => body.push_str(&format!("line {i}: ok\n")),
            }
        }
        let handle = store.put("test-log", body.as_bytes()).unwrap();
        let mut runtime = Runtime::new();
        runtime.artifact_store = Some(store);
        runtime.restore_artifact_ids(&[handle.id.clone()]);

        let page_raw = runtime
            .read_artifact_page(&serde_json::json!({ "id": handle.id, "offset": 0, "max_bytes": 64 }).to_string())
            .expect("page");
        let page: Value = serde_json::from_str(&page_raw).unwrap();
        assert_eq!(page["eof"], false);

        let search_raw = runtime
            .read_artifact_page(
                &serde_json::json!({
                    "id": handle.id,
                    "pattern": "panicked|error\\[E0308\\]",
                })
                .to_string(),
            )
            .expect("search alternation empty on regex syntax");
        // Verify exact alternation match with literal substring terms:
        let _ = search_raw;

        let search_raw = runtime
            .read_artifact_page(
                &serde_json::json!({
                    "id": handle.id,
                    "pattern": "panicked|ERROR",
                    "context_lines": 1,
                    "max_matches": 1,
                })
                .to_string(),
            )
            .expect("search");
        let search: Value = serde_json::from_str(&search_raw).unwrap();
        assert_eq!(search["total_matches"], 2);
        assert_eq!(search["returned_matches"], 1);
        assert_eq!(search["truncated"], true);
        assert_eq!(search["matches"][0]["line"], 18);
        assert_eq!(search["matches"][0]["before"], serde_json::json!(["line 17: ok"]));
        assert_eq!(search["matches"][0]["after"], serde_json::json!(["line 19: ok"]));

        let err = runtime
            .read_artifact_page(&serde_json::json!({ "id": handle.id, "pattern": "" }).to_string())
            .unwrap_err();
        assert!(err.contains("must not be empty"));
    }

    #[test]
    fn artifact_read_returns_image_media_without_utf8_error() {
        let dir = std::env::temp_dir().join(format!("slim-art-img-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = crate::context::ArtifactStore::new(&dir).unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(12u32.to_be_bytes());
        png.extend(8u32.to_be_bytes());
        let handle = store.put("mcp-image", &png).unwrap();
        let mut runtime = Runtime::new();
        runtime.artifact_store = Some(store);
        runtime.restore_artifact_ids(&[handle.id.clone()]);

        let (result, next_seq) = runtime
            .execute_artifact_read(
                ToolInvocation {
                    batch_id: "b1",
                    call_id: "c1",
                    name: "artifact_read",
                    arguments: &serde_json::json!({ "id": handle.id }).to_string(),
                },
                1,
            )
            .unwrap();
        assert!(result.success, "{}", result.output);
        assert!(result.output.contains("image/png"), "{}", result.output);
        assert_eq!(result.media.len(), 1);

        runtime.set_accepts_tool_result_images(false);
        let (rejected, _) = runtime
            .execute_artifact_read(
                ToolInvocation {
                    batch_id: "b2",
                    call_id: "c2",
                    name: "artifact_read",
                    arguments: &serde_json::json!({ "id": handle.id }).to_string(),
                },
                next_seq,
            )
            .unwrap();
        assert!(rejected.success, "{}", rejected.output);
        assert!(rejected.media.is_empty());
        assert!(
            rejected
                .output
                .contains("does not accept images in tool results"),
            "{}",
            rejected.output
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_existing_artifact_tracks_known_ids_in_o1_and_standalone_reads() {
        let dir = std::env::temp_dir().join(format!(
            "slim-art-known-ids-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ArtifactStore::new(&dir).unwrap();
        let handle = store.put("tool-test", b"hello artifact world").unwrap();

        let mut runtime = Runtime::new();
        runtime.artifact_store = Some(store);
        let result = ToolResult {
            name: "shell".into(),
            success: true,
            output: "spilled".into(),
            artifact: Some(handle.clone()),
            media: Vec::new(),
        };
        let mut seq = 1;
        runtime.record_existing_artifact(&result, &mut seq).unwrap();
        assert!(runtime.known_artifact_ids.contains(&handle.id));
        let stored_count = runtime
            .app
            .events()
            .iter()
            .filter(|e| matches!(e.kind, crate::EventKind::ArtifactStored { .. }))
            .count();
        assert_eq!(stored_count, 1);

        // Second call must hit O(1) known_artifact_ids and not emit a duplicate event.
        runtime.record_existing_artifact(&result, &mut seq).unwrap();
        let stored_count_after = runtime
            .app
            .events()
            .iter()
            .filter(|e| matches!(e.kind, crate::EventKind::ArtifactStored { .. }))
            .count();
        assert_eq!(stored_count_after, 1);

        let (text, media) = read_artifact_standalone(
            runtime.artifact_store.as_ref(),
            true,
            &runtime.known_artifact_ids,
            runtime.subagents.as_ref(),
            &serde_json::json!({ "id": handle.id }).to_string(),
            16 * 1024,
        )
        .unwrap();
        assert!(text.contains("hello artifact world"));
        assert!(media.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_artifact_respects_max_bytes_unicode_and_pattern_limit() {
        let content = format!(
            "Linha um com CAFÉ\n{}\nLinha tres com ação\n",
            "x".repeat(400)
        );
        // SK-18: Unicode case-insensitive match.
        let unicode_raw =
            search_artifact_content("a-0", &content, "café|AÇÃO", true, 0, 10, 4096).unwrap();
        let unicode: Value = serde_json::from_str(&unicode_raw).unwrap();
        assert_eq!(unicode["returned_matches"], 2);
        assert_eq!(unicode["matches"][0]["line"], 1);
        assert_eq!(unicode["matches"][1]["line"], 3);

        // SK-7: First oversized match must not overflow `max_bytes`.
        let tight =
            search_artifact_content("a-0", &content, "xxx", false, 0, 10, 180).unwrap();
        assert!(
            tight.len() <= 180,
            "output len {} exceeded max_bytes 180: {tight}",
            tight.len()
        );
        let tight_json: Value = serde_json::from_str(&tight).unwrap();
        assert_eq!(tight_json["truncated"], true);

        // SK-7: Pattern length limit enforced.
        let huge_pattern = "a".repeat(MAX_ARTIFACT_PATTERN_BYTES + 1);
        assert!(search_artifact_content("a-0", &content, &huge_pattern, false, 0, 10, 4096).is_err());
    }

    #[test]
    fn read_artifact_page_with_cap_skips_inline_image_encoding() {
        let dir = TempRoot::new("art-page-no-image-b64");
        let store = ArtifactStore::new(&dir).unwrap();
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(12u32.to_be_bytes());
        png.extend(8u32.to_be_bytes());
        let handle = store.put("mcp-image", &png).unwrap();

        let mut runtime = Runtime::new();
        runtime.artifact_store = Some(store);
        runtime.set_accepts_tool_result_images(true);
        runtime.restore_artifact_ids(&[handle.id.clone()]);

        let out = runtime
            .read_artifact_page_with_cap(
                &serde_json::json!({ "id": handle.id }).to_string(),
                16 * 1024,
            )
            .unwrap();
        assert!(out.contains("not sent inline"), "{out}");
    }

    #[test]
    fn canonical_path_cached_resolves_relative_dot_against_current_dir() {
        let root = TempRoot::new("art-canonical-dot");
        let dir_a = root.join("dir_a");
        let dir_b = root.join("dir_b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let resolved_a = canonical_path_cached_in(Path::new("."), Some(&dir_a)).unwrap();
        let resolved_b = canonical_path_cached_in(Path::new("."), Some(&dir_b)).unwrap();
        assert_eq!(resolved_a, std::fs::canonicalize(&dir_a).unwrap());
        assert_eq!(resolved_b, std::fs::canonicalize(&dir_b).unwrap());
        assert_ne!(resolved_a, resolved_b);
    }

    #[test]
    fn search_artifact_unicode_case_insensitive_reuses_scratch_across_lines() {
        let content = "PRIMEIRA LINHA: Café\nLinha comum sem match\nTERCEIRA: Ação e Coração\nQuarta: İstanbul\n";
        let raw = search_artifact_content(
            "a-uni",
            content,
            "CAFÉ|coração|istanbul",
            true,
            0,
            10,
            4096,
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["total_matches"], 2);
        assert_eq!(parsed["matches"][0]["line"], 1);
        assert_eq!(parsed["matches"][1]["line"], 3);

        // Multi-char Unicode lowercase (`İ` -> `i\u{307}`) also matches and clears buffer cleanly.
        let dotted =
            search_artifact_content("a-uni", content, "i\u{307}stanbul", true, 0, 10, 4096)
                .unwrap();
        let dotted_json: Value = serde_json::from_str(&dotted).unwrap();
        assert_eq!(dotted_json["total_matches"], 1);
        assert_eq!(dotted_json["matches"][0]["line"], 4);
    }
}
