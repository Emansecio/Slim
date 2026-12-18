use crate::provider::{ProviderMessage, ProviderToolCall};

pub fn mode_name(mode: crate::OperatingMode) -> &'static str {
    match mode {
        crate::OperatingMode::Auto => "Auto",
        crate::OperatingMode::ReadOnly => "Read-only",
        crate::OperatingMode::Plan => "Plan",
        crate::OperatingMode::Code => "Code",
    }
}

/// Suffix on the run's anchor user message ([`ChannelFrame`]). Durable JSONL stores the prompt only;
/// [`super::without_workspace_snapshot`] strips this with the workspace listing.
pub(super) const CHANNEL_MARKER: &str = "\n\nHarness channel:";

const PROJECTION_CACHE_BYTES: usize = 1024 * 1024;
const PROJECTION_CACHE_ENTRIES: usize = 64;
/// Smaller `write`, `patch`, `subagent`, `mcp` or `codemode` arguments are not worth eliding.
const MIN_ELIDED_WRITE_BYTES: usize = 512;
const MIN_ELIDED_PATCH_BYTES: usize = 512;
const MIN_ELIDED_SUBAGENT_BYTES: usize = 512;
const MIN_ELIDED_MCP_BYTES: usize = 512;
const MIN_ELIDED_CODEMODE_BYTES: usize = 96;

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

type ProjectionCacheKey = (String, u64, usize);

struct CachedWrite {
    receipt: String,
    projected: String,
}

impl CachedWrite {
    fn bytes(&self, key_id_len: usize) -> usize {
        key_id_len + self.receipt.len() + self.projected.len()
    }
}

#[derive(Default)]
pub(super) struct WriteProjectionCache {
    entries: std::collections::HashMap<ProjectionCacheKey, CachedWrite>,
    bytes: usize,
}

impl WriteProjectionCache {
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    fn get(&self, id: &str, args_hash: u64, args_len: usize) -> Option<&CachedWrite> {
        self.entries.get(&(id.to_owned(), args_hash, args_len))
    }

    fn insert(
        &mut self,
        id: &str,
        args_hash: u64,
        args_len: usize,
        receipt: String,
        projected: &str,
    ) {
        let bytes = id.len() + receipt.len() + projected.len();
        // Keep entries reused by the next forward scan; FIFO would thrash when
        // the history exceeds the cap. Check capacity before inserting.
        if self.entries.len() >= PROJECTION_CACHE_ENTRIES
            || self.bytes + bytes > PROJECTION_CACHE_BYTES
        {
            return;
        }
        let key = (id.into(), args_hash, args_len);
        if let Some(prev) = self.entries.insert(
            key,
            CachedWrite {
                receipt,
                projected: projected.into(),
            },
        ) {
            self.bytes = self.bytes.saturating_sub(prev.bytes(id.len()));
        }
        self.bytes += bytes;
    }
}

/// Where a run puts the channel overlay, fixed when the run starts (and again
/// when a compaction rewrites the history). The provider caches the request
/// prefix: a stanza that followed the newest user message would move onto
/// every message the loop injects (reviews, steers, notes, shell completions)
/// and change the message it left.
#[derive(Clone, Debug, Default)]
pub(super) struct ChannelFrame {
    /// The user message that carries the stanza: the one that started the run.
    anchor: Option<usize>,
    /// The MCP awareness block as it was when the frame was made; its status
    /// labels change while servers connect.
    mcp_servers: Option<String>,
    /// The anchors of the session's earlier runs, with the exact text each
    /// carried then. They keep it so the provider still finds the prefix it
    /// cached for those runs.
    prior: Vec<(usize, String)>,
    /// Whether ad-hoc `subagent` / `subagent_control` tools are advertised on this turn.
    subagents: bool,
}

impl ChannelFrame {
    pub(super) fn new(messages: &[ProviderMessage], mcp_servers: Option<String>) -> Self {
        Self::with_prior(messages, mcp_servers, Vec::new())
    }

    /// [`Self::new`] keeping `prior` anchors (message index, text) as they were.
    pub(super) fn with_prior(
        messages: &[ProviderMessage],
        mcp_servers: Option<String>,
        prior: Vec<(usize, String)>,
    ) -> Self {
        Self {
            anchor: messages.iter().rposition(|message| message.role == "user"),
            mcp_servers,
            prior,
            subagents: false,
        }
    }

    pub(super) fn with_subagents(mut self, enabled: bool) -> Self {
        self.subagents = enabled;
        self
    }

    /// The frame for `messages` that replace the history this one described.
    /// The new prefix is cached from scratch anyway, so the MCP labels are
    /// read again (`mcp_servers`) instead of staying as they were at the start.
    pub(super) fn rebuilt_for(messages: &[ProviderMessage], mcp_servers: Option<String>) -> Self {
        Self::new(messages, mcp_servers)
    }

    /// The user message this frame's own stanza goes on, over `messages`.
    pub(super) fn current_anchor(&self, messages: &[ProviderMessage]) -> Option<usize> {
        self.anchor
            .filter(|index| messages.get(*index).is_some_and(|m| m.role == "user"))
            .or_else(|| messages.iter().rposition(|message| message.role == "user"))
    }

    /// Whether the most recent prior anchor already carried `text` verbatim.
    pub(super) fn matches_latest_prior(&self, text: &str) -> bool {
        self.prior
            .last()
            .is_some_and(|(_, prior_text)| prior_text == text)
    }

    /// The exact text the overlay appends to this frame's anchor.
    pub(super) fn applied_text(&self, mode: crate::OperatingMode, can_ask: bool) -> String {
        let mut text = channel_stanza(mode, can_ask).to_owned();
        if let Some(block) = self
            .mcp_servers
            .as_deref()
            .filter(|_| mode.allows_mutation())
        {
            text.push_str("\n\n");
            text.push_str(block);
        }
        if self.subagents && mode != crate::OperatingMode::Code {
            text.push_str("\n\nAd-hoc subagents: call `subagent` (<=6 parallel) and `subagent_control` to parallelize independent work.");
        }
        text
    }
}

/// Facts that match advertised tools: `ask_question` only when Auto has a route.
pub(super) struct ChannelOverlay<'a> {
    messages: &'a mut [ProviderMessage],
    /// The user messages carrying a stanza and their lengths without it.
    applied: Vec<(usize, usize)>,
    original_arguments: Vec<(usize, usize, String)>,
}

impl<'a> ChannelOverlay<'a> {
    /// Applies the channel stanza and MCP awareness block at the frame's
    /// message (Code/Auto), stripping prior stale stanzas and restoring them on
    /// drop. Without a usable anchor the newest user message carries them.
    #[cfg(test)]
    pub(super) fn apply_with_mcp(
        messages: &'a mut [ProviderMessage],
        mode: crate::OperatingMode,
        can_ask: bool,
        cache: Option<&mut WriteProjectionCache>,
        frame: &ChannelFrame,
    ) -> Self {
        Self::apply_with_mcp_and_cache_policy(messages, mode, can_ask, cache, frame, true)
    }

    pub(super) fn apply_with_mcp_and_cache_policy(
        messages: &'a mut [ProviderMessage],
        mode: crate::OperatingMode,
        can_ask: bool,
        cache: Option<&mut WriteProjectionCache>,
        frame: &ChannelFrame,
        allow_delayed_elision: bool,
    ) -> Self {
        let original_arguments = project_completed_writes(messages, cache, allow_delayed_elision);
        let current = frame.current_anchor(messages);
        let targets = frame
            .prior
            .iter()
            .filter(|(index, _)| {
                Some(*index) != current && messages.get(*index).is_some_and(|m| m.role == "user")
            })
            .map(|(index, text)| (*index, text.as_str()))
            .collect::<Vec<_>>();
        let current_text = frame.applied_text(mode, can_ask);
        // If the most recent prior anchor already carries the exact same stanza
        // (same mode, ask_question availability, MCP block, and subagent flag),
        // avoid re-appending an identical copy on follow-up user turns while
        // keeping every prior anchor intact for prompt-cache stability.
        let current_needed = current
            .filter(|_| targets.last().map(|(_, text)| *text) != Some(current_text.as_str()));
        let mut applied = Vec::with_capacity(targets.len() + usize::from(current_needed.is_some()));
        for (index, text) in targets
            .into_iter()
            .chain(current_needed.map(|index| (index, current_text.as_str())))
        {
            let content = &mut messages[index].content;
            if let Some(at) = content.find(CHANNEL_MARKER) {
                content.truncate(at);
            }
            let original_len = content.len();
            content.push_str(text);
            applied.push((index, original_len));
        }
        Self {
            messages,
            applied,
            original_arguments,
        }
    }

    pub(super) fn view(&self) -> &[ProviderMessage] {
        self.messages
    }
}

impl Drop for ChannelOverlay<'_> {
    fn drop(&mut self) {
        for (message, call, original) in self.original_arguments.drain(..) {
            self.messages[message].tool_calls[call].arguments = original;
        }
        for (index, original_len) in self.applied.drain(..) {
            self.messages[index].content.truncate(original_len);
        }
    }
}

struct ToolResultIndex<'a> {
    by_call: std::collections::HashMap<(&'a str, &'a str), Vec<(usize, &'a str)>>,
    assistant_after: Vec<usize>,
}

impl<'a> ToolResultIndex<'a> {
    fn build(messages: &'a [ProviderMessage]) -> Self {
        let mut by_call: std::collections::HashMap<(&'a str, &'a str), Vec<(usize, &'a str)>> =
            std::collections::HashMap::new();
        for (idx, message) in messages.iter().enumerate() {
            if message.role == "tool" {
                if let (Some(name), Some(call_id)) =
                    (message.name.as_deref(), message.tool_call_id.as_deref())
                {
                    by_call
                        .entry((name, call_id))
                        .or_default()
                        .push((idx, message.content.as_str()));
                }
            }
        }
        let mut assistant_after = vec![0usize; messages.len()];
        let mut seen_assistants = 0usize;
        for idx in (0..messages.len()).rev() {
            assistant_after[idx] = seen_assistants;
            if messages[idx].role == "assistant" {
                seen_assistants += 1;
            }
        }
        Self {
            by_call,
            assistant_after,
        }
    }
}

fn is_projectable_mcp_name(name: &str) -> bool {
    name == "mcp" || name.starts_with("mcp__")
}

fn mcp_result_succeeded(content: &str) -> bool {
    let trimmed = content.trim_start();
    if trimmed.is_empty() || trimmed.contains("\"isError\":true") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    !lower.starts_with("error:")
        && !lower.starts_with("invalid ")
        && !lower.starts_with("mcp ")
        && !lower.starts_with("mcp tool")
        && !lower.starts_with("failed")
        && !lower.starts_with("refused")
        && !lower.starts_with("denied")
        && !lower.starts_with("timeout")
        && !lower.starts_with("timed out")
}

fn tool_result_matches_success(call_name: &str, content: &str, receipt: &str) -> bool {
    match call_name {
        "write" => content.starts_with("written ") && content.contains(receipt),
        "patch" => content.starts_with("patched "),
        "subagent" => {
            let lower = content.trim_start().to_ascii_lowercase();
            let header_line = lower.lines().next().unwrap_or("");
            !lower.is_empty()
                && !lower.starts_with("error:")
                && !lower.starts_with("invalid ")
                && !lower.starts_with("argumentos inválidos")
                && !lower.starts_with("argumentos invalidos")
                && !lower.starts_with("subagent failed")
                && !lower.starts_with("subagents are not")
                && !lower.starts_with("subagents cannot")
                && !lower.starts_with("subagentes não ")
                && !lower.starts_with("subagentes nao ")
                && !lower.starts_with("subagentes indisponíveis")
                && !lower.starts_with("subagentes indisponiveis")
                && !(lower.starts_with("subagente ") && header_line.contains("desapareceu"))
                && !(header_line.starts_with("[subagent ")
                    && (header_line.contains("] falhou")
                        || header_line.contains("] cancelado")
                        || header_line.contains("] interrompido")
                        || header_line.contains("] espera interrompida")))
        }
        "codemode" | "batch_code" => {
            !content.starts_with("codemode failed after ")
                && !content.starts_with("batch_code failed after ")
                && !content.starts_with("codemode is not available ")
                && !content.starts_with("batch_code is disabled")
        }
        name if is_projectable_mcp_name(name) => mcp_result_succeeded(content),
        _ => false,
    }
}

// Change only the provider view, never the transcript, journal or execution input.
// Require the native success receipt to match the payload; errors and incomplete
// calls must retain their content for recovery. Small writes are not worth eliding.
fn project_completed_writes(
    messages: &mut [ProviderMessage],
    mut cache: Option<&mut WriteProjectionCache>,
    allow_delayed_elision: bool,
) -> Vec<(usize, usize, String)> {
    if let Some(cache) = &mut cache {
        reconcile_cache(cache, messages);
    }
    let result_index = ToolResultIndex::build(messages);
    let mut replacements = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != "assistant" {
            continue;
        }
        for (call_index, call) in message.tool_calls.iter().enumerate() {
            if let Some(projected) = project_call_indexed(
                messages,
                Some(&result_index),
                index,
                call,
                cache.as_deref_mut(),
                allow_delayed_elision,
            ) {
                replacements.push((index, call_index, projected));
            }
        }
    }
    for (message, call, arguments) in &mut replacements {
        std::mem::swap(
            &mut messages[*message].tool_calls[*call].arguments,
            arguments,
        );
    }
    replacements
}

/// Compaction or revised history must free capacity for current writes.
fn reconcile_cache(cache: &mut WriteProjectionCache, messages: &[ProviderMessage]) {
    if cache.entries.is_empty() {
        return;
    }
    let mut present: std::collections::HashSet<(&str, u64, usize)> =
        std::collections::HashSet::with_capacity(cache.entries.len());
    for message in messages {
        if message.role != "assistant" {
            continue;
        }
        for call in &message.tool_calls {
            present.insert((
                call.id.as_str(),
                fnv1a_64(call.arguments.as_bytes()),
                call.arguments.len(),
            ));
        }
    }
    cache
        .entries
        .retain(|(id, hash, len), _| present.contains(&(id.as_str(), *hash, *len)));
    cache.bytes = cache
        .entries
        .iter()
        .map(|((id, _, _), entry)| entry.bytes(id.len()))
        .sum();
}

/// The elided arguments for a completed large `write`, `patch`, `subagent`,
/// `codemode`, or `mcp` call (in `messages[index]`), or `None` when it must
/// stay verbatim. A fresh projection is remembered in `cache`.
fn project_call_indexed(
    messages: &[ProviderMessage],
    result_index: Option<&ToolResultIndex<'_>>,
    index: usize,
    call: &ProviderToolCall,
    cache: Option<&mut WriteProjectionCache>,
    allow_delayed_elision: bool,
) -> Option<String> {
    use sha2::{Digest, Sha256};
    let min_bytes = match call.name.as_str() {
        "write" => MIN_ELIDED_WRITE_BYTES,
        "patch" => MIN_ELIDED_PATCH_BYTES,
        "subagent" => MIN_ELIDED_SUBAGENT_BYTES,
        "codemode" | "batch_code" => MIN_ELIDED_CODEMODE_BYTES,
        name if is_projectable_mcp_name(name) => MIN_ELIDED_MCP_BYTES,
        _ => return None,
    };
    if call.arguments.len() <= min_bytes {
        return None;
    }
    let succeeded = |receipt: &str| {
        if let Some(idx) = result_index {
            idx.by_call
                .get(&(call.name.as_str(), call.id.as_str()))
                .is_some_and(|entries| {
                    entries.iter().any(|&(msg_idx, content)| {
                        msg_idx > index
                            && tool_result_matches_success(call.name.as_str(), content, receipt)
                    })
                })
        } else {
            messages[index + 1..].iter().any(|result| {
                result.role == "tool"
                    && result.name.as_deref() == Some(call.name.as_str())
                    && result.tool_call_id.as_deref() == Some(call.id.as_str())
                    && tool_result_matches_success(call.name.as_str(), &result.content, receipt)
            })
        }
    };
    let args_hash = fnv1a_64(call.arguments.as_bytes());
    let args_len = call.arguments.len();
    if let Some(entry) = cache
        .as_deref()
        .and_then(|cache| cache.get(&call.id, args_hash, args_len))
    {
        // A cached projection is not a cached success: check the receipt again.
        return succeeded(&entry.receipt).then(|| entry.projected.clone());
    }
    let mut arguments = serde_json::from_str::<serde_json::Value>(&call.arguments).ok()?;
    let (receipt, projected) = match call.name.as_str() {
        "write" => {
            let content = arguments.get("content")?.as_str()?;
            let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
            let receipt = format!(
                "; bytes={}; sha256={}; exists=true;",
                content.len(),
                &hash[..12]
            );
            if !succeeded(&receipt) {
                return None;
            }
            arguments["content"] = serde_json::Value::String(format!(
                "[successful write content elided; bytes={}; sha256={hash}]",
                content.len()
            ));
            (receipt, arguments.to_string())
        }
        "subagent" => {
            if !succeeded("") {
                return None;
            }
            let prompt = arguments.get("prompt")?.as_str()?;
            if prompt.len() <= MIN_ELIDED_SUBAGENT_BYTES {
                return None;
            }
            let hash = format!("{:x}", Sha256::digest(prompt.as_bytes()));
            arguments["prompt"] = serde_json::Value::String(format!(
                "[completed subagent brief elided; bytes={}; sha256={}]",
                prompt.len(),
                &hash[..12]
            ));
            (String::new(), arguments.to_string())
        }
        "patch" => {
            if !succeeded("") {
                return None;
            }
            let obj = arguments.as_object_mut()?;
            let edits_count = obj
                .get("edits")
                .and_then(serde_json::Value::as_array)
                .map_or(1, Vec::len);
            if !obj.contains_key("edits")
                && !obj.contains_key("expected")
                && !obj.contains_key("replacement")
            {
                return None;
            }
            obj.remove("expected");
            obj.remove("replacement");
            let hash = format!("{:x}", Sha256::digest(call.arguments.as_bytes()));
            obj.insert(
                "edits".into(),
                serde_json::Value::String(format!(
                    "[successful patch elided; edits={edits_count}; bytes={}; sha256={}]",
                    call.arguments.len(),
                    &hash[..12]
                )),
            );
            (String::new(), arguments.to_string())
        }
        "codemode" | "batch_code" => {
            let tool_label = call.name.as_str();
            let is_completed = succeeded("");
            let is_superseded_failure = allow_delayed_elision && !is_completed && {
                    let has_failure = if let Some(idx) = result_index {
                        idx.by_call
                            .get(&(tool_label, call.id.as_str()))
                            .is_some_and(|entries| {
                                entries.iter().any(|&(msg_idx, content)| {
                                    msg_idx > index
                                        && (content.starts_with("codemode failed after ")
                                            || content.starts_with("batch_code failed after "))
                                })
                            })
                    } else {
                        messages[index + 1..].iter().any(|result| {
                            result.role == "tool"
                                && result.name.as_deref() == Some(tool_label)
                                && result.tool_call_id.as_deref() == Some(call.id.as_str())
                                && (result.content.starts_with("codemode failed after ")
                                    || result.content.starts_with("batch_code failed after "))
                        })
                    };
                    let assistant_turns_after = result_index
                        .and_then(|idx| idx.assistant_after.get(index).copied())
                        .unwrap_or_else(|| {
                            messages[index + 1..]
                                .iter()
                                .filter(|m| m.role == "assistant")
                                .count()
                        });
                    has_failure && assistant_turns_after >= 2
                };
            if !is_completed && !is_superseded_failure {
                return None;
            }
            let code = arguments.get("code")?.as_str()?;
            let raw_summary =
                crate::tools::summarize_tool_arguments_for(tool_label, &call.arguments)
                    .replace("*/", "* /")
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
            let summary: String = raw_summary.chars().take(48).collect();
            let note = if is_superseded_failure {
                format!(
                    "[superseded failed {tool_label} program elided ({}B; never resend this marker)]",
                    code.len(),
                )
            } else if summary.is_empty() {
                format!(
                    "[completed {tool_label} program elided ({}B; never resend this marker)]",
                    code.len(),
                )
            } else {
                format!(
                    "[completed {tool_label} program elided ({}B; first={summary}; never resend this marker)]",
                    code.len(),
                )
            };
            arguments["code"] = serde_json::Value::String(note);
            (String::new(), arguments.to_string())
        }
        name if is_projectable_mcp_name(name) => {
            if !succeeded("") {
                return None;
            }
            let obj = arguments.as_object_mut()?;
            let hash = format!("{:x}", Sha256::digest(call.arguments.as_bytes()));
            if name == "mcp" {
                let action = obj.get("action").and_then(serde_json::Value::as_str);
                if matches!(action, Some("list" | "describe" | "status")) {
                    return None;
                }
                if !obj.contains_key("arguments") {
                    return None;
                }
                obj.insert(
                    "arguments".into(),
                    serde_json::Value::String(format!(
                        "[completed mcp arguments elided; bytes={}; sha256={}]",
                        call.arguments.len(),
                        &hash[..12]
                    )),
                );
                (String::new(), arguments.to_string())
            } else {
                let mut elided_any = false;
                for (key, value) in obj.iter_mut() {
                    if matches!(
                        key.as_str(),
                        "path" | "id" | "server" | "tool" | "action" | "name" | "key"
                    ) {
                        continue;
                    }
                    let serialized_len = match value {
                        serde_json::Value::String(s) => s.len(),
                        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                            value.to_string().len()
                        }
                        _ => 0,
                    };
                    if serialized_len > 128 {
                        *value = serde_json::Value::String(format!(
                            "[completed mcp payload elided; bytes={serialized_len}; sha256={}]",
                            &hash[..12]
                        ));
                        elided_any = true;
                    }
                }
                if !elided_any {
                    return None;
                }
                (String::new(), arguments.to_string())
            }
        }
        _ => return None,
    };
    if projected.len() >= call.arguments.len() {
        return None;
    }
    if let Some(cache) = cache {
        cache.insert(&call.id, args_hash, args_len, receipt, &projected);
    }
    Some(projected)
}

/// Bytes of a call's arguments as the provider view sends them: a completed
/// large `write` goes out as the short projection, everything else whole.
pub(super) fn wire_argument_bytes(
    messages: &[ProviderMessage],
    index: usize,
    call: &ProviderToolCall,
) -> usize {
    project_call_indexed(messages, None, index, call, None, false)
        .map_or(call.arguments.len(), |projected| projected.len())
}

/// The script shell the Auto stanzas name, so the model writes for the shell
/// that actually runs (`tools::shell`).
#[cfg(windows)]
macro_rules! shell_note {
    () => {
        " Shell runs PowerShell, not bash."
    };
}
#[cfg(target_os = "macos")]
macro_rules! shell_note {
    () => {
        " Shell runs bash on macOS, not PowerShell; BSD tools (`sed -i ''`)."
    };
}
#[cfg(all(not(windows), not(target_os = "macos")))]
macro_rules! shell_note {
    () => {
        " Shell runs bash, not PowerShell."
    };
}

pub(super) fn channel_stanza(mode: crate::OperatingMode, can_ask: bool) -> &'static str {
    match (mode, can_ask) {
        (crate::OperatingMode::Auto, true) => {
            concat!("\n\nHarness channel: Auto, interactive. Act without asking. Batch multi-file read/search/disjoint edits via batch_code. Use ask_question only before uncovered irreversible data loss, external/prod writes, secret exposure, or unresolvable decisions.", shell_note!())
        }
        (crate::OperatingMode::Auto, false) => {
            concat!("\n\nHarness channel: Auto, unattended. Batch multi-file read/search/disjoint edits via batch_code. ask_question is not available; pick the best reading and finish. Skip only uncovered irreversible data loss, external/prod writes, or secret exposure and report why.", shell_note!())
        }
        (crate::OperatingMode::Code, true) => {
            concat!("\n\nHarness channel: Code, interactive. Act via codemode: combine search+read+patch+check in 1 cell (Promise.all), call finish(concise_answer) once checks pass to skip a closing turn, and return distilled summaries. Use ask_question only before irreversible loss, prod writes, secrets, or unresolvable decisions.", shell_note!())
        }
        (crate::OperatingMode::Code, false) => {
            concat!("\n\nHarness channel: Code, unattended. Act via codemode: combine search+read+patch+check in 1 cell (Promise.all), call finish(concise_answer) once checks pass to skip a closing turn, and return distilled summaries. ask_question is not available; skip only irreversible loss, prod writes, or secrets and report why.", shell_note!())
        }
        (crate::OperatingMode::Plan, _) => {
            "\n\nHarness channel: Plan. Inspect and report only; mutations, shell, todo, skill and ask_question unavailable."
        }
        (crate::OperatingMode::ReadOnly, true) => {
            "\n\nHarness channel: Read-only, interactive. Inspect only; Use ask_question for undiscoverable decisions. write, patch, shell, todo and skill unavailable."
        }
        (crate::OperatingMode::ReadOnly, false) => {
            "\n\nHarness channel: Read-only. Inspect only; write, patch, shell, todo, skill and ask_question unavailable."
        }
    }
}

/// Code mode advertises only these tools: the program runner and the meta
/// tools whose result belongs to the conversation (a question, the visible
/// plan, skill instructions, a stored artifact). Workspace and MCP tools are
/// reached from a `codemode` program, which calls the registry itself.
const CODE_MODE_DIRECT_TOOLS: [&str; 8] = [
    "codemode",
    "artifact_read",
    "history_recall",
    "ask_question",
    "todo",
    "skill",
    "subagent",
    "subagent_control",
];

/// Prefix for in-process Swarm coordination MCP tools (`slim_swarm`) allowed
/// directly in Code mode so Swarm workers can run in Code mode while keeping
/// all other direct MCP tools routed through `codemode`.
pub(super) const CODE_MODE_ALLOWED_DIRECT_MCP_PREFIX: &str = "mcp__slim_swarm__";

pub(super) fn is_code_mode_allowed_direct_mcp(name: &str) -> bool {
    name.starts_with(CODE_MODE_ALLOWED_DIRECT_MCP_PREFIX)
        && name.len() > CODE_MODE_ALLOWED_DIRECT_MCP_PREFIX.len()
}

/// Refusal for a provider call that Code mode does not accept directly.
/// `None` in every other mode and for the tools Code mode advertises.
pub(super) fn code_mode_direct_refusal(mode: crate::OperatingMode, name: &str) -> Option<String> {
    (mode == crate::OperatingMode::Code
        && !CODE_MODE_DIRECT_TOOLS.contains(&name)
        && !is_code_mode_allowed_direct_mcp(name))
    .then(|| {
        format!(
            "{} is not callable directly in Code mode; call it from a codemode program: slim.<tool>(args) for native tools, tools.call('mcp.server.tool', args) for MCP",
            name.chars().take(64).collect::<String>()
        )
    })
}

/// Like [`code_mode_direct_refusal`], but verifies `mcp__slim_swarm__*` actually
/// resolves to an in-process host `slim_swarm` server on `mcp`.
pub(super) fn code_mode_direct_refusal_for(
    mode: crate::OperatingMode,
    name: &str,
    mcp: Option<&crate::mcp::McpManager>,
) -> Option<String> {
    if mode == crate::OperatingMode::Code
        && is_code_mode_allowed_direct_mcp(name)
        && !mcp.is_some_and(|manager| manager.is_code_mode_direct_tool(name))
    {
        return Some(format!(
            "{} is not callable directly in Code mode; call it from a codemode program: slim.<tool>(args) for native tools, tools.call('mcp.server.tool', args) for MCP",
            name.chars().take(64).collect::<String>()
        ));
    }
    code_mode_direct_refusal(mode, name)
}

/// Refusal when the model mimics prior Code-mode history and calls `codemode`
/// in Auto mode even though no MCP servers are enabled.
pub(super) fn auto_mode_codemode_refusal(
    mode: crate::OperatingMode,
    name: &str,
    mcp_enabled: bool,
) -> Option<String> {
    (mode == crate::OperatingMode::Auto && name == "codemode" && !mcp_enabled).then(|| {
        "codemode is not available in Auto mode without MCP servers; call native workspace tools (read, list, search, write, patch, shell) directly".to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::{channel_stanza, CHANNEL_MARKER};
    use crate::OperatingMode;

    impl<'a> super::ChannelOverlay<'a> {
        pub(super) fn apply(
            messages: &'a mut [crate::provider::ProviderMessage],
            mode: OperatingMode,
            can_ask: bool,
            cache: Option<&mut super::WriteProjectionCache>,
        ) -> Self {
            Self::apply_with_mcp(
                messages,
                mode,
                can_ask,
                cache,
                &super::ChannelFrame::default(),
            )
        }
    }

    fn cached_write_fixture(count: usize) -> Vec<crate::provider::ProviderMessage> {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        use sha2::{Digest, Sha256};
        let mut messages = vec![ProviderMessage::user("implement")];
        for index in 0..count {
            let content = format!("source {index} ação 日本語\n").repeat(1400);
            let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
            let id = format!("write-{index}");
            messages.push(ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: id.clone(),
                    name: "write".into(),
                    arguments: serde_json::json!({"path":format!("{index}.rs"),"content":content})
                        .to_string(),
                }],
            ));
            messages.push(ProviderMessage::tool(
                "write",
                id,
                format!(
                    "written {index}.rs; bytes={}; sha256={}; exists=true; do not re-read",
                    content.len(),
                    &hash[..12]
                ),
            ));
        }
        messages
    }

    #[test]
    fn write_projection_cache_rechecks_receipts_arguments_and_bounds() {
        let mut messages = cached_write_fixture(1);
        let original = messages.clone();
        let mut cache = super::WriteProjectionCache::default();
        for _ in 0..2 {
            let view = super::ChannelOverlay::apply(
                &mut messages,
                OperatingMode::Auto,
                false,
                Some(&mut cache),
            );
            assert!(view.view()[1].tool_calls[0]
                .arguments
                .contains("content elided"));
            drop(view);
            assert_eq!(messages, original);
            assert_eq!(cache.entries.len(), 1);
        }
        for failure in [
            "error: failed",
            "written 0.rs; bytes=1; sha256=bad; exists=true;",
        ] {
            messages[2].content = failure.into();
            let view = super::ChannelOverlay::apply(
                &mut messages,
                OperatingMode::Auto,
                false,
                Some(&mut cache),
            );
            assert_eq!(
                view.view()[1].tool_calls[0].arguments,
                original[1].tool_calls[0].arguments
            );
        }
        messages = original;
        messages[1].tool_calls[0].arguments = messages[1].tool_calls[0]
            .arguments
            .replace("source 0", "source 1");
        let view = super::ChannelOverlay::apply(
            &mut messages,
            OperatingMode::Auto,
            false,
            Some(&mut cache),
        );
        assert!(!view.view()[1].tool_calls[0]
            .arguments
            .contains("content elided"));
        drop(view);
        messages = cached_write_fixture(80);
        drop(super::ChannelOverlay::apply(
            &mut messages,
            OperatingMode::Auto,
            false,
            Some(&mut cache),
        ));
        assert!(cache.entries.len() <= super::PROJECTION_CACHE_ENTRIES);
        assert!(cache.bytes <= super::PROJECTION_CACHE_BYTES);
        let bytes = cache.bytes;
        cache.insert(
            "oversized",
            super::fnv1a_64(b"oversized"),
            9,
            "ok".into(),
            &"x".repeat(super::PROJECTION_CACHE_BYTES),
        );
        assert_eq!(cache.bytes, bytes);
        let retained: std::collections::HashSet<_> =
            cache.entries.keys().map(|(id, _, _)| id.clone()).collect();
        drop(super::ChannelOverlay::apply(
            &mut messages,
            OperatingMode::Auto,
            false,
            Some(&mut cache),
        ));
        assert_eq!(
            cache
                .entries
                .keys()
                .map(|(id, _, _)| id.clone())
                .collect::<std::collections::HashSet<_>>(),
            retained
        );
        // A compacted history releases old entries and admits the remaining ones.
        let mut drained = std::collections::HashSet::new();
        for msg in &messages {
            for c in &msg.tool_calls {
                if retained.contains(&c.id) {
                    drained.insert(c.id.clone());
                }
            }
        }
        messages.retain(|msg| {
            !msg.tool_calls.iter().any(|c| drained.contains(&c.id))
                && !msg
                    .tool_call_id
                    .as_ref()
                    .is_some_and(|id| drained.contains(id))
        });
        drop(super::ChannelOverlay::apply(
            &mut messages,
            OperatingMode::Auto,
            false,
            Some(&mut cache),
        ));
        assert!(cache
            .entries
            .keys()
            .all(|(id, _, _)| !retained.contains(id)));
        assert!(!cache.entries.is_empty());
        cache.clear();
        assert!(cache.entries.is_empty());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn mcp_write_arguments_are_elided_after_success_and_preserved_on_error() {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        let big_payload = "line of content\n".repeat(80);
        let direct_args = serde_json::json!({
            "path": "notes.md",
            "content": big_payload,
        })
        .to_string();
        let dispatch_args = serde_json::json!({
            "action": "call",
            "server": "docs",
            "tool": "update_page",
            "arguments": {"id": "p1", "body": big_payload},
        })
        .to_string();
        let mut messages = vec![
            ProviderMessage::user("update docs"),
            ProviderMessage::assistant(
                "",
                vec![
                    ProviderToolCall {
                        id: "mcp-ok".into(),
                        name: "mcp__docs__write_note".into(),
                        arguments: direct_args.clone(),
                    },
                    ProviderToolCall {
                        id: "mcp-err".into(),
                        name: "mcp__docs__write_note".into(),
                        arguments: direct_args.clone(),
                    },
                    ProviderToolCall {
                        id: "mcp-dispatch".into(),
                        name: "mcp".into(),
                        arguments: dispatch_args.clone(),
                    },
                ],
            ),
            ProviderMessage::tool("mcp__docs__write_note", "mcp-ok", "updated ok"),
            ProviderMessage::tool(
                "mcp__docs__write_note",
                "mcp-err",
                "Error: permission denied",
            ),
            ProviderMessage::tool("mcp", "mcp-dispatch", "{\"ok\":true}"),
        ];
        let mut cache = super::WriteProjectionCache::default();
        let overlay = super::ChannelOverlay::apply(
            &mut messages,
            OperatingMode::Auto,
            false,
            Some(&mut cache),
        );
        let calls = &overlay.view()[1].tool_calls;
        assert!(
            calls[0].arguments.contains("completed mcp payload elided"),
            "direct MCP success should elide large payload: {}",
            calls[0].arguments
        );
        assert!(
            calls[0].arguments.contains("notes.md"),
            "direct MCP should keep path key: {}",
            calls[0].arguments
        );
        assert_eq!(
            calls[1].arguments, direct_args,
            "failed MCP call must keep verbatim arguments for recovery"
        );
        assert!(
            calls[2]
                .arguments
                .contains("completed mcp arguments elided"),
            "mcp dispatch success should elide arguments: {}",
            calls[2].arguments
        );
        assert!(calls[2].arguments.contains("update_page"));
        drop(overlay);
        assert_eq!(messages[1].tool_calls[0].arguments, direct_args);
        assert_eq!(messages[1].tool_calls[2].arguments, dispatch_args);
    }

    #[test]
    #[ignore = "manual paired preparation benchmark; no network"]
    fn write_projection_cache_measurement() {
        use crate::provider::{OpenAiCompatibleAdapter, ProviderAdapter, ProviderConfig};
        let adapter = OpenAiCompatibleAdapter::new(ProviderConfig::openai(
            "http://127.0.0.1:1",
            "fixture",
            "unused",
        ))
        .unwrap();
        for count in [0, 1, 8, 40] {
            let mut history = cached_write_fixture(count);
            let original = history.clone();
            let argument_bytes: usize = history
                .iter()
                .flat_map(|message| &message.tool_calls)
                .map(|call| call.arguments.len())
                .sum();
            let cache = std::sync::Mutex::new(super::WriteProjectionCache::default());
            let mut samples: [Vec<f64>; 3] = std::array::from_fn(|_| Vec::new());
            let mut expected = None;
            for sample in 0..33 {
                // Alternate baseline ordering to reduce warm-up/order bias.
                let order = if sample % 2 == 0 {
                    [0, 1, 2]
                } else {
                    [1, 2, 0]
                };
                for variant in order {
                    if variant == 1 {
                        cache.lock().unwrap().clear();
                    }
                    let started = std::time::Instant::now();
                    let view = if variant == 0 {
                        super::ChannelOverlay::apply(&mut history, OperatingMode::Auto, false, None)
                    } else {
                        super::ChannelOverlay::apply(
                            &mut history,
                            OperatingMode::Auto,
                            false,
                            Some(&mut cache.lock().unwrap()),
                        )
                    };
                    let request = adapter
                        .build_messages_request_with_tools_checked(view.view(), &[])
                        .unwrap();
                    drop(view);
                    let micros = started.elapsed().as_secs_f64() * 1_000_000.0;
                    if sample > 0 {
                        samples[variant].push(micros);
                    }
                    if let Some(body) = &expected {
                        assert_eq!(&request.body, body);
                    } else {
                        expected = Some(request.body.clone());
                    }
                    std::hint::black_box(request);
                    assert_eq!(history, original);
                }
            }
            for (variant, timings) in samples.iter_mut().enumerate() {
                timings.sort_by(f64::total_cmp);
                eprintln!("projection writes={count} variant={variant} n={} median_us={:.3} min_us={:.3} max_us={:.3} arguments_bytes={argument_bytes} cache_bytes={}",
                timings.len(), timings[timings.len()/2], timings[0], timings.last().unwrap(), cache.lock().unwrap().bytes);
            }
        }
    }

    #[test]
    fn completed_write_projection_preserves_canonical_history_and_recovery() {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        use sha2::{Digest, Sha256};
        let content = "a日本語\n".repeat(3000);
        let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
        let arguments = serde_json::json!({"path":"file.rs", "content":content}).to_string();
        let call = ProviderToolCall {
            id: "write-1".into(),
            name: "write".into(),
            arguments: arguments.clone(),
        };
        let mut messages = vec![
            ProviderMessage::user("implement"),
            ProviderMessage::assistant("", vec![call]),
            ProviderMessage::tool(
                "write",
                "write-1",
                format!(
                    "written file.rs; bytes={}; sha256={}; exists=true; do not re-read",
                    content.len(),
                    &hash[..12]
                ),
            ),
        ];
        let canonical = messages.clone();
        for _ in 0..2 {
            let overlay =
                super::ChannelOverlay::apply(&mut messages, OperatingMode::Auto, false, None);
            let projected = &overlay.view()[1].tool_calls[0].arguments;
            assert!(projected.len() < 400);
            assert!(projected.contains(&hash));
            assert!(!projected.contains(&content));
            drop(overlay);
            assert_eq!(messages, canonical);
        }
        for receipt in [
            "error: write failed",
            "written file.rs; bytes=1; sha256=invalid; exists=true;",
        ] {
            messages[2].content = receipt.into();
            let overlay =
                super::ChannelOverlay::apply(&mut messages, OperatingMode::Auto, false, None);
            assert_eq!(overlay.view()[1].tool_calls[0].arguments, arguments);
        }
        messages.pop();
        let overlay = super::ChannelOverlay::apply(&mut messages, OperatingMode::Auto, false, None);
        assert_eq!(overlay.view()[1].tool_calls[0].arguments, arguments);
    }

    #[test]
    fn requests_of_one_run_serialize_the_earlier_messages_identically() {
        use crate::provider::{
            OpenAiCompatibleAdapter, ProviderAdapter, ProviderConfig, ProviderMessage,
            ProviderToolCall,
        };
        let adapter = OpenAiCompatibleAdapter::new(ProviderConfig::openai(
            "http://127.0.0.1:1",
            "fixture",
            "unused",
        ))
        .unwrap();
        let call = ProviderToolCall {
            id: "call-1".into(),
            name: "read".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        };
        let mut messages = vec![
            ProviderMessage::user("implement"),
            ProviderMessage::assistant("", vec![call]),
            ProviderMessage::tool("read", "call-1", "fn main() {}"),
        ];
        let frame = super::ChannelFrame::new(&messages, Some("MCP servers (1)\n- fs".into()));
        let serialized = |messages: &mut [ProviderMessage], frame: &super::ChannelFrame| {
            let overlay = super::ChannelOverlay::apply_with_mcp(
                messages,
                OperatingMode::Auto,
                false,
                None,
                frame,
            );
            let request = adapter
                .build_messages_request_with_tools_checked(overlay.view(), &[])
                .unwrap();
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            body["messages"].as_array().unwrap().clone()
        };
        let first = serialized(&mut messages, &frame);
        assert!(first
            .iter()
            .any(|message| message.to_string().contains("Harness channel")));
        // The loop injects user messages: a review, a steer, a note.
        messages.push(ProviderMessage::assistant("step", Vec::new()));
        messages.push(ProviderMessage::user("Review the todo list."));
        messages.push(ProviderMessage::user("Diagnostics note."));
        let second = serialized(&mut messages, &frame);
        assert_eq!(second[..first.len()], first[..]);
        let stanzas = second
            .iter()
            .filter(|message| message.to_string().contains("Harness channel"))
            .count();
        assert_eq!(stanzas, 1);
        // Without a frame the newest user message carries it, which is what
        // changed the earlier message on every injection.
        let moved = serialized(&mut messages, &super::ChannelFrame::default());
        assert_ne!(moved[..first.len()], first[..]);
        // A compaction rewrites the history: the frame is rebuilt for it.
        let rebuilt = super::ChannelFrame::rebuilt_for(
            &messages[2..],
            Some("MCP servers (1)\n- fs (ready)".into()),
        );
        assert_eq!(
            rebuilt.mcp_servers.as_deref(),
            Some("MCP servers (1)\n- fs (ready)")
        );
        assert_ne!(rebuilt.mcp_servers, frame.mcp_servers);
        assert_eq!(rebuilt.anchor, Some(3));
    }

    #[test]
    fn later_runs_keep_the_earlier_anchors_as_they_were_serialized() {
        use crate::provider::{
            OpenAiCompatibleAdapter, ProviderAdapter, ProviderConfig, ProviderMessage,
        };
        let adapter = OpenAiCompatibleAdapter::new(ProviderConfig::openai(
            "http://127.0.0.1:1",
            "fixture",
            "unused",
        ))
        .unwrap();
        let serialized = |messages: &mut [ProviderMessage], frame: &super::ChannelFrame| {
            let overlay = super::ChannelOverlay::apply_with_mcp(
                messages,
                OperatingMode::Auto,
                true,
                None,
                frame,
            );
            let request = adapter
                .build_messages_request_with_tools_checked(overlay.view(), &[])
                .unwrap();
            let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
            body["messages"].as_array().unwrap().clone()
        };
        let mut messages = vec![ProviderMessage::user("first prompt")];
        let first_run = super::ChannelFrame::new(&messages, Some("MCP servers (1)\n- fs".into()));
        let first = serialized(&mut messages, &first_run);
        messages.push(ProviderMessage::assistant("done", Vec::new()));
        // The second run: its own anchor is the new prompt, and the first
        // prompt still carries exactly what the first run sent (the MCP
        // labels of that time included), so the cached prefix is read back.
        messages.push(ProviderMessage::user("second prompt"));
        let prior = vec![(0, first_run.applied_text(OperatingMode::Auto, true))];
        let second_run = super::ChannelFrame::with_prior(
            &messages,
            Some("MCP servers (1)\n- fs (ready)".into()),
            prior,
        );
        assert_eq!(second_run.current_anchor(&messages), Some(2));
        let second = serialized(&mut messages, &second_run);
        // Index 0 is the system prompt of the chat wire.
        assert_eq!(second[..first.len()], first[..]);
        assert!(second[3].to_string().contains("fs (ready)"));
        assert_eq!(
            second
                .iter()
                .filter(|message| message.to_string().contains("Harness channel"))
                .count(),
            2
        );
        // Without the prior anchor the first prompt loses its stanza.
        let forgetful = super::ChannelFrame::new(&messages, None);
        let moved = serialized(&mut messages, &forgetful);
        assert_ne!(moved[1], first[1]);
        // The canonical history never holds a stanza.
        assert_eq!(messages[0].content, "first prompt");
        assert_eq!(messages[2].content, "second prompt");
    }

    #[test]
    fn channel_stanza_matches_advertised_ask_question() {
        let interactive = channel_stanza(OperatingMode::Auto, true);
        let unattended = channel_stanza(OperatingMode::Auto, false);
        assert!(interactive.starts_with(CHANNEL_MARKER));
        assert!(unattended.starts_with(CHANNEL_MARKER));
        assert!(interactive.contains("Auto, interactive"));
        assert!(interactive.contains("Use ask_question"));
        assert!(!interactive.contains("unattended"));
        assert!(unattended.contains("Auto, unattended"));
        assert!(unattended.contains("ask_question is not available"));
        assert!(!unattended.contains("Auto, interactive"));
        assert!(interactive.ends_with(shell_note!()));
        assert!(unattended.ends_with(shell_note!()));
        assert!(!channel_stanza(OperatingMode::Plan, true).contains("Shell runs"));
        assert!(!channel_stanza(OperatingMode::ReadOnly, true).contains("Shell runs"));
        assert!(channel_stanza(OperatingMode::Plan, true).contains("Plan."));
        assert!(!channel_stanza(OperatingMode::Plan, true).contains("Use ask_question"));
        let readonly = channel_stanza(OperatingMode::ReadOnly, true);
        assert!(readonly.contains("Read-only, interactive"));
        assert!(readonly.contains("Use ask_question"));
        assert!(!channel_stanza(OperatingMode::ReadOnly, false).contains("Use ask_question"));
    }

    #[test]
    fn code_stanza_steers_to_codemode_and_matches_advertised_ask_question() {
        let interactive = channel_stanza(OperatingMode::Code, true);
        let unattended = channel_stanza(OperatingMode::Code, false);
        for stanza in [interactive, unattended] {
            assert!(stanza.starts_with(CHANNEL_MARKER));
            assert!(stanza.contains("codemode"));
            assert!(stanza.contains("Promise.all"));
            assert!(stanza.ends_with(shell_note!()));
            assert!(!stanza.contains("Auto"));
        }
        assert!(interactive.contains("Code, interactive"));
        assert!(interactive.contains("Use ask_question"));
        assert!(unattended.contains("Code, unattended"));
        assert!(unattended.contains("ask_question is not available"));
        assert!(!unattended.contains("Use ask_question"));
    }

    #[test]
    fn code_mode_refuses_every_direct_call_except_its_advertised_tools() {
        use super::code_mode_direct_refusal;
        for name in ["codemode", "artifact_read", "ask_question", "todo", "skill"] {
            assert_eq!(code_mode_direct_refusal(OperatingMode::Code, name), None);
        }
        for name in [
            "read",
            "list",
            "search",
            "write",
            "patch",
            "shell",
            "shell_job",
            "mcp",
            "mcp__fs__read",
            "no_such_tool",
        ] {
            let refusal = code_mode_direct_refusal(OperatingMode::Code, name).expect(name);
            assert!(refusal.starts_with(name), "{refusal}");
            assert!(refusal.contains("not callable directly in Code mode"));
            assert!(refusal.contains("codemode"));
            for mode in [
                OperatingMode::Auto,
                OperatingMode::ReadOnly,
                OperatingMode::Plan,
            ] {
                assert_eq!(code_mode_direct_refusal(mode, name), None, "{mode:?}");
            }
        }
        assert_eq!(
            code_mode_direct_refusal(OperatingMode::Code, "mcp__slim_swarm__board_post"),
            None
        );
        assert_eq!(
            code_mode_direct_refusal(OperatingMode::Code, "mcp__slim_swarm__team"),
            None
        );
        assert!(code_mode_direct_refusal(OperatingMode::Code, "mcp__slim_swarm__").is_some());
        assert!(code_mode_direct_refusal(OperatingMode::Code, "mcp__slim_swarm_evil__x").is_some());
        let long = "x".repeat(500);
        let refusal = code_mode_direct_refusal(OperatingMode::Code, &long).unwrap();
        assert!(refusal.starts_with(&"x".repeat(64)));
        assert!(!refusal.starts_with(&"x".repeat(65)));
    }

    #[test]
    fn completed_large_codemode_calls_are_elided_while_failed_ones_stay_verbatim() {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        let big_code = format!("const ok = true;\n{}", "// pad\n".repeat(700));
        let mid_code = format!("const mid = 1;\n{}", "// pad\n".repeat(200));
        let tiny_code = "return 42;";
        let fail_code = format!("const fail = true;\n{}", "// pad\n".repeat(700));
        let mut messages = vec![
            ProviderMessage::user("run"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "c1".into(),
                    name: "codemode".into(),
                    arguments: serde_json::json!({"code": big_code}).to_string(),
                }],
            ),
            ProviderMessage::tool("codemode", "c1", "{\"done\":true}"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "c2".into(),
                    name: "codemode".into(),
                    arguments: serde_json::json!({"code": fail_code}).to_string(),
                }],
            ),
            ProviderMessage::tool(
                "codemode",
                "c2",
                "codemode failed after 0 tool call(s); stored values and prior tool effects remain, do not replay the cell automatically.\nError: boom",
            ),
            ProviderMessage::assistant(
                "",
                vec![
                    ProviderToolCall {
                        id: "c3".into(),
                        name: "codemode".into(),
                        arguments: serde_json::json!({"code": mid_code}).to_string(),
                    },
                    ProviderToolCall {
                        id: "c4".into(),
                        name: "codemode".into(),
                        arguments: serde_json::json!({"code": tiny_code}).to_string(),
                    },
                ],
            ),
            ProviderMessage::tool("codemode", "c3", "1"),
            ProviderMessage::tool("codemode", "c4", "42"),
        ];
        let mut cache = super::WriteProjectionCache::default();
        let overlay = super::ChannelOverlay::apply(
            &mut messages,
            OperatingMode::Code,
            false,
            Some(&mut cache),
        );
        let view = overlay.view();
        let ok_args = &view[1].tool_calls[0].arguments;
        assert!(ok_args.contains("completed codemode program elided"));
        assert!(ok_args.contains("first=const ok = true;"));
        assert!(!ok_args.contains("/*"));
        assert!(ok_args.contains("never resend this marker"));
        assert!(view[3].tool_calls[0]
            .arguments
            .contains("const fail = true;"));
        let mid_args = &view[5].tool_calls[0].arguments;
        assert!(
            mid_args.contains("completed codemode program elided"),
            "1.5 KiB cell above 1 KiB threshold should elide: {mid_args}"
        );
        assert!(mid_args.contains("first=const mid = 1;"));
        assert_eq!(
            view[5].tool_calls[1].arguments,
            serde_json::json!({"code": tiny_code}).to_string()
        );
        drop(overlay);
        assert!(messages[1].tool_calls[0].arguments.contains("// pad"));
        assert!(messages[5].tool_calls[0].arguments.contains("// pad"));
    }

    #[test]
    fn auto_mode_refuses_codemode_only_when_mcp_is_absent() {
        use super::auto_mode_codemode_refusal;
        let refusal = auto_mode_codemode_refusal(OperatingMode::Auto, "codemode", false)
            .expect("Auto without MCP must guide back to native tools");
        assert!(refusal.contains("native workspace tools"));
        assert_eq!(
            auto_mode_codemode_refusal(OperatingMode::Auto, "codemode", true),
            None
        );
        assert_eq!(
            auto_mode_codemode_refusal(OperatingMode::Code, "codemode", false),
            None
        );
        assert_eq!(
            auto_mode_codemode_refusal(OperatingMode::Auto, "read", false),
            None
        );
    }

    #[test]
    fn codemode_elides_medium_programs_above_384_bytes_and_keeps_refused_calls_verbatim() {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        let medium = format!("const ok = 1;\n{}", "// pad\n".repeat(70));
        assert!(medium.len() > super::MIN_ELIDED_CODEMODE_BYTES && medium.len() < 1024);
        let refused_code = format!("const bad = 1;\n{}", "// pad\n".repeat(70));
        let mut messages = vec![
            ProviderMessage::user("run"),
            ProviderMessage::assistant(
                "",
                vec![
                    ProviderToolCall {
                        id: "m1".into(),
                        name: "codemode".into(),
                        arguments: serde_json::json!({"code": medium}).to_string(),
                    },
                    ProviderToolCall {
                        id: "m2".into(),
                        name: "codemode".into(),
                        arguments: serde_json::json!({"code": refused_code}).to_string(),
                    },
                ],
            ),
            ProviderMessage::tool("codemode", "m1", "{\"ok\":true}"),
            ProviderMessage::tool(
                "codemode",
                "m2",
                "codemode is not available in Auto mode without MCP servers; call native workspace tools directly",
            ),
        ];
        let overlay = super::ChannelOverlay::apply(&mut messages, OperatingMode::Code, false, None);
        assert!(overlay.view()[1].tool_calls[0]
            .arguments
            .contains("completed codemode program elided"));
        assert!(overlay.view()[1].tool_calls[1]
            .arguments
            .contains("const bad = 1;"));
    }

    #[test]
    fn completed_large_patch_calls_are_projected_while_failures_stay_verbatim() {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        let big_expected = "old line;\n".repeat(200);
        let big_replacement = "new line;\n".repeat(200);
        let ok_args = serde_json::json!({
            "path": "src/lib.rs",
            "edits": [{"expected": big_expected, "replacement": big_replacement}]
        })
        .to_string();
        let fail_args = serde_json::json!({
            "path": "src/other.rs",
            "edits": [{"expected": big_expected, "replacement": big_replacement}]
        })
        .to_string();
        assert!(ok_args.len() > super::MIN_ELIDED_PATCH_BYTES);
        let mut messages = vec![
            ProviderMessage::user("patch files"),
            ProviderMessage::assistant(
                "",
                vec![
                    ProviderToolCall {
                        id: "p1".into(),
                        name: "patch".into(),
                        arguments: ok_args.clone(),
                    },
                    ProviderToolCall {
                        id: "p2".into(),
                        name: "patch".into(),
                        arguments: fail_args.clone(),
                    },
                ],
            ),
            ProviderMessage::tool(
                "patch",
                "p1",
                "patched src/lib.rs; 1 edits applied atomically",
            ),
            ProviderMessage::tool(
                "patch",
                "p2",
                "patch failed: expected text not found\nCurrent file is below:",
            ),
        ];
        let mut cache = super::WriteProjectionCache::default();
        let overlay = super::ChannelOverlay::apply(
            &mut messages,
            OperatingMode::Auto,
            false,
            Some(&mut cache),
        );
        let p1 = &overlay.view()[1].tool_calls[0].arguments;
        assert!(p1.contains("successful patch elided; edits=1"), "{p1}");
        assert!(!p1.contains("old line;"));
        assert_eq!(overlay.view()[1].tool_calls[1].arguments, fail_args);
        drop(overlay);
        assert_eq!(messages[1].tool_calls[0].arguments, ok_args);
    }

    #[test]
    fn identical_channel_stanza_is_not_duplicated_across_runs_and_subagent_briefs_elide() {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        let brief = "Investigate every caller and report exact file:line findings. ".repeat(20);
        let sub_args = serde_json::json!({"role": "Audit callers", "prompt": brief}).to_string();
        let mut messages = vec![
            ProviderMessage::user("first prompt"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "sa-1".into(),
                    name: "subagent".into(),
                    arguments: sub_args.clone(),
                }],
            ),
            ProviderMessage::tool("subagent", "sa-1", "Found 3 callers in src/lib.rs."),
            ProviderMessage::assistant("done", Vec::new()),
            ProviderMessage::user("second prompt"),
        ];
        let first_frame = super::ChannelFrame::new(&messages[..1], Some("MCP servers: fs".into()))
                .with_subagents(true);
        let first_text = first_frame.applied_text(OperatingMode::Auto, true);
        let second_frame = super::ChannelFrame::with_prior(
            &messages,
            Some("MCP servers: fs".into()),
            vec![(0, first_text)],
        )
        .with_subagents(true);
        let overlay = super::ChannelOverlay::apply_with_mcp(
            &mut messages,
            OperatingMode::Auto,
            true,
            None,
            &second_frame,
        );
        // Prior anchor keeps the stanza once; identical follow-up user turn does not repeat it.
        assert!(overlay.view()[0].content.contains("Harness channel: Auto"));
        assert!(!overlay.view()[4].content.contains("Harness channel"));
        // Completed subagent prompt argument is elided while keeping role intact.
        let projected = &overlay.view()[1].tool_calls[0].arguments;
        assert!(
            projected.contains("completed subagent brief elided"),
            "{projected}"
        );
        assert!(projected.contains("Audit callers"), "{projected}");
        assert!(!projected.contains("Investigate every caller"));
        drop(overlay);
        assert_eq!(messages[1].tool_calls[0].arguments, sub_args);
    }

    #[test]
    fn failed_or_cancelled_portuguese_subagent_results_are_not_elided() {
        for failure in [
            "[subagent sub-1 · Audit] falhou: timeout na API",
            "[subagent sub-1 · Audit] cancelado (Cancelado)",
            "[subagent sub-1 · Audit] espera interrompida/cancelada enquanto status=Running · Lendo",
            "Argumentos inválidos: missing field `prompt`",
            "Subagentes não podem criar sub-subagentes (profundidade máxima = 1).",
            "Subagentes não estão habilitados nesta execução.",
            "Subagente sub-1 desapareceu.",
        ] {
            assert!(
                !super::tool_result_matches_success("subagent", failure, ""),
                "failed subagent output must not be treated as success: {failure}"
            );
        }
        assert!(super::tool_result_matches_success(
            "subagent",
            "[subagent sub-1 · Audit · 2 passos · 410 ms]\nO teste falhou antes mas agora passou.",
            ""
        ));
        assert!(super::tool_result_matches_success(
            "subagent",
            "Subagente sub-1 iniciado em segundo plano.",
            ""
        ));
    }

    #[test]
    fn superseded_failed_codemode_arguments_elide_after_two_assistant_turns() {
        use crate::provider::{ProviderMessage, ProviderToolCall};
        let fail_code = format!("const bad = true;\n{}", "// pad\n".repeat(120));
        let mut messages = vec![
            ProviderMessage::user("run"),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "f1".into(),
                    name: "codemode".into(),
                    arguments: serde_json::json!({"code": fail_code}).to_string(),
                }],
            ),
            ProviderMessage::tool(
                "codemode",
                "f1",
                "codemode failed after 0 tool call(s).\nError: syntax",
            ),
            ProviderMessage::assistant(
                "",
                vec![ProviderToolCall {
                    id: "ok1".into(),
                    name: "codemode".into(),
                    arguments: serde_json::json!({"code": "return 1;"}).to_string(),
                }],
            ),
            ProviderMessage::tool("codemode", "ok1", "1"),
            ProviderMessage::assistant("recovered", Vec::new()),
        ];
        let overlay = super::ChannelOverlay::apply(&mut messages, OperatingMode::Code, false, None);
        let projected = &overlay.view()[1].tool_calls[0].arguments;
        assert!(
            projected.contains("superseded failed codemode program elided"),
            "{projected}"
        );
        assert!(!projected.contains("// pad"));
        drop(overlay);

        // When prompt caching is active (`allow_delayed_elision = false`), failed
        // codemode arguments stay verbatim instead of busting KV-cache 2 turns later.
        let frame = super::ChannelFrame::new(&messages, None);
        let cached_overlay = super::ChannelOverlay::apply_with_mcp_and_cache_policy(
            &mut messages,
            OperatingMode::Code,
            false,
            None,
            &frame,
            false,
        );
        assert!(
            cached_overlay.view()[1].tool_calls[0]
                .arguments
                .contains("// pad"),
            "active prompt cache must keep superseded failed codemode verbatim"
        );
    }
}
